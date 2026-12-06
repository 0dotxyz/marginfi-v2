//! The borrow-order tests' fixture: a lender-floated USDC bank, a SOL-collateralized borrower with
//! an order on it, and a keeper.

use fixed::types::I80F48;
use fixtures::bank::BankFixture;
use fixtures::marginfi_account::{MarginfiAccountFixture, RebalanceBankMeta};
use fixtures::rebalance::{
    drive_rate, fund_keeper_for_fees, fund_lender, rebalance_move, record_pda_at,
};
use fixtures::spl::{balance_of, TokenAccountFixture};
use fixtures::test::{BASE_TS, DEFAULT_USDC_TEST_BANK_CONFIG, PYTH_SOL_FEED, PYTH_USDC_FEED};
use fixtures::{native, prelude::*};
use marginfi::state::{
    bank::BankImpl,
    marginfi_account::calc_value,
    rate::{
        borrow_rate_at, debt_index_of, maybe_realized_supply_apr, realized_borrow_apr,
        yield_index_of, NativeRateModel,
    },
};
use marginfi_type_crate::constants::{
    BORROW_ORDER_FILL_DUST_ATOMS, INTEREST_MIN_WINDOW_SECONDS, PREMIUM_ACTIVE,
};
use marginfi_type_crate::types::{
    centi_to_u32, milli_to_u32, u32_to_milli, Balance, BalanceSide, BankConfigOpt, BorrowOrder,
    BorrowOrderRates, EmodeEntry, InterestRateConfigOpt, PremiumEntry, PriceBias, RebalanceOrder,
    RequirementType, WrappedI80F48,
};
use solana_program_test::BanksClientError;
use solana_sdk::{
    instruction::{AccountMeta, Instruction},
    pubkey::Pubkey,
    signature::Keypair,
    signer::Signer as _,
    transaction::Transaction,
};

pub const WINDOW: i64 = INTEREST_MIN_WINDOW_SECONDS as i64;
/// USDC the lender floats, against which the order borrows.
pub const FLOAT: f64 = 10_000.0;
/// SOL the borrower posts, at the $10 test oracle.
pub const COLLATERAL: f64 = 500.0;
const TAG_STABLE: u16 = 100;
const TAG_SOL: u16 = 200;
const TAG_DESTINATION: u16 = 300;
const TAG_SECOND_DEBT: u16 = 400;
const TAG_FIXED: u16 = 500;
const EMODE_TAG_SOL: u16 = 1;
const EMODE_TAG_DEBT: u16 = 2;

pub fn apr(percent: f64) -> u32 {
    milli_to_u32(I80F48::from_num(percent / 100.0))
}

pub fn usdc(ui: f64) -> u64 {
    native!(ui, "USDC", f64)
}

/// The lowest encoded level strictly over `apr`.
pub fn level_over(apr: I80F48) -> u32 {
    let mut level = milli_to_u32(apr);
    while u32_to_milli(level) <= apr {
        level += 1;
    }
    level
}

/// The highest encoded level strictly under `apr`.
pub fn level_under(apr: I80F48) -> u32 {
    let mut level = milli_to_u32(apr);
    while u32_to_milli(level) >= apr {
        level -= 1;
    }
    level
}

/// The largest open up to `top` for which `fits` holds. `fits` may fail for small sizes and hold
/// for larger ones, so the search walks down from the top a `granule` at a time.
fn largest_fit(top: u64, granule: u64, fits: impl Fn(u64) -> bool) -> u64 {
    let mut lo = top;
    while lo > 0 && !fits(lo) {
        lo = lo.saturating_sub(granule);
    }
    let mut hi = lo.saturating_add(granule.saturating_sub(1)).min(top);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// The smallest and the largest full open of `order` up to `top`, by `room`: the largest clears
/// the health buffer, and the smallest leaves no more room than a granule of its total.
pub fn full_fills(order: &BorrowOrder, top: u64, room: impl Fn(u64) -> Option<u64>) -> (u64, u64) {
    let (mut lo, mut hi) = (0, top);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if room(mid).is_some() {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let most = lo;
    let leaves_a_granule_at_most = |fill: u64| {
        let room = room(fill).unwrap();
        room <= BorrowOrder::granule_of(order.open_total(fill, room))
    };
    let (mut lo, mut hi) = (1, most);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if leaves_a_granule_at_most(mid) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    (lo, most)
}

/// An update that leaves every field of the order as it is.
pub fn no_update() -> marginfi::instruction::MarginfiAccountUpdateBorrowOrder {
    marginfi::instruction::MarginfiAccountUpdateBorrowOrder {
        amount: None,
        open_below_apr: None,
        close_above_apr: None,
        cooldown_seconds: None,
        window_seconds: None,
        keeper_tip: None,
        open_above_spread: None,
        close_below_spread: None,
        max_slippage: None,
        fill_to_health: None,
    }
}

async fn pin_clock(test_f: &TestFixture, ts: i64) {
    test_f.pin_clock(ts, &[PYTH_SOL_FEED, PYTH_USDC_FEED]).await;
}

/// One more native USDC bank in the fixture's group, at `seed`.
pub async fn add_usdc_bank(test_f: &TestFixture, seed: u64) -> anyhow::Result<BankFixture> {
    let config = *DEFAULT_USDC_TEST_BANK_CONFIG;
    Ok(test_f
        .marginfi_group
        .try_lending_pool_add_bank_with_seed(&test_f.usdc_mint, None, config, seed)
        .await?)
}

pub struct BorrowOrderFixture {
    pub test_f: TestFixture,
    pub account_f: MarginfiAccountFixture,
    pub order: Pubkey,
    pub keeper: Keypair,
    pub keeper_usdc: Pubkey,
    /// Where the keeper receives the collateral a close withdraws to sell.
    pub keeper_collateral: Pubkey,
    /// The bank whose deposit a wallet order's close sells, when the params name one.
    pub collateral: Option<BankFixture>,
    /// The authority's USDC ATA, the only place a wallet fill may deliver to.
    pub owner_usdc: Pubkey,
    /// The native USDC banks the order may deposit into, when the params ask for any. A fill
    /// deposits into the first unless the test names another.
    pub destinations: Vec<BankFixture>,
    pub now: i64,
}

pub struct Params {
    /// Zero sets no open level.
    pub open_below: u32,
    /// Repay once the realized rate rises over this; `None` opens only.
    pub close_above: Option<u32>,
    pub amount: f64,
    pub cooldown: u32,
    pub window: u32,
    /// Lamports the keeper is paid per fill from the account's fee pool.
    pub keeper_tip: u64,
    /// Same-mint banks the order may deposit into: none for a wallet order, two or more for a
    /// reverse order.
    pub destinations: usize,
    /// USDC a third party borrows before the first reading, so the bank charges a real rate.
    pub utilize: f64,
    /// Charge a 1% premium on USDC borrowed against SOL.
    pub premium: bool,
    /// SOL the borrower posts, at the $10 test oracle.
    pub collateral: f64,
    /// The margin and cooldown of a reverse order's rebalance order; `None` takes the defaults.
    pub min_improvement: Option<I80F48>,
    pub rebalance_cooldown: Option<u64>,
    /// Open while the destination pays this much over the borrow's cost, and close once it pays
    /// less than this over it.
    pub open_spread: Option<u32>,
    pub close_spread: Option<u32>,
    /// A wallet order's close sells the borrower's collateral, taking at most this much over what
    /// it repays. `None` names no collateral bank.
    pub max_slippage: Option<u32>,
    /// The collateral sold is $1,000 of the fixed-price token the borrower posts, not their SOL.
    pub sells_fixed: bool,
    /// USDC the borrower takes by hand before the order is placed.
    pub owes: f64,
    /// USDC of their own the borrower deposits into the first destination before the order is
    /// placed.
    pub holds: f64,
    /// Fill to the account's health, less the health buffer, whatever `amount` says.
    pub fill_to_health: bool,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            open_below: apr(100.0),
            close_above: None,
            amount: 1_000.0,
            cooldown: 0,
            window: INTEREST_MIN_WINDOW_SECONDS,
            keeper_tip: 0,
            destinations: 0,
            utilize: 0.0,
            premium: false,
            collateral: COLLATERAL,
            min_improvement: None,
            rebalance_cooldown: None,
            open_spread: None,
            close_spread: None,
            max_slippage: None,
            sells_fixed: false,
            owes: 0.0,
            holds: 0.0,
            fill_to_health: false,
        }
    }
}

/// The slippage a close that sells collateral is allowed, encoded as the order stores it.
pub fn slippage(percent: f64) -> u32 {
    centi_to_u32(I80F48::from_num(percent / 100.0))
}

/// An order with one destination bank and a close level, opened while the bank was idle.
pub fn round_trip() -> Params {
    Params {
        destinations: 1,
        close_above: Some(apr(150.0)),
        ..Default::default()
    }
}

pub async fn setup(p: Params) -> anyhow::Result<BorrowOrderFixture> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    pin_clock(&test_f, BASE_TS).await;

    let usdc = test_f.get_bank(&BankMint::Usdc);
    let sol = test_f.get_bank(&BankMint::Sol);

    if p.premium {
        let group_f = &test_f.marginfi_group;
        group_f
            .try_configure_group_premium(PremiumEntry {
                collateral_tag: TAG_SOL,
                liability_tag: TAG_STABLE,
                rate: apr(1.0),
            })
            .await?;
        group_f
            .try_configure_bank_premium(usdc, TAG_STABLE, true)
            .await?;
        group_f
            .try_configure_bank_premium(sol, TAG_SOL, true)
            .await?;
    }

    let lender = test_f.create_marginfi_account().await;
    let lender_usdc = usdc.mint.create_token_account_and_mint_to(FLOAT).await;
    lender
        .try_bank_deposit(lender_usdc.key, usdc, FLOAT, None)
        .await?;

    if p.utilize > 0.0 {
        let driver_collateral = p.utilize / 10.0 * 3.0;
        let driver = test_f.create_marginfi_account().await;
        let driver_sol = sol
            .mint
            .create_token_account_and_mint_to(driver_collateral)
            .await;
        driver
            .try_bank_deposit(driver_sol.key, sol, driver_collateral, None)
            .await?;
        let driver_usdc = usdc.mint.create_empty_token_account().await;
        driver
            .try_bank_borrow(driver_usdc.key, usdc, p.utilize)
            .await?;
    }

    let account_f = test_f.create_marginfi_account().await;
    let borrower_sol = sol
        .mint
        .create_token_account_and_mint_to(p.collateral)
        .await;
    account_f
        .try_bank_deposit(borrower_sol.key, sol, p.collateral, None)
        .await?;
    let owner = test_f.context.borrow().payer.pubkey();
    let owner_usdc = TokenAccountFixture::new_from_ata(
        test_f.context.clone(),
        &usdc.mint.key,
        &owner,
        &usdc.mint.token_program,
    )
    .await
    .key;

    let mut destinations = Vec::new();
    for i in 0..p.destinations as u64 {
        let seed = if i == 0 { 901 } else { 909 + i };
        destinations.push(add_usdc_bank(&test_f, seed).await?);
    }

    let keeper = Keypair::new();
    fund_keeper_for_fees(&test_f, &keeper).await?;
    // A full close's repay rounds up to the atom, which the keeper covers out of a small float.
    let keeper_usdc = usdc
        .mint
        .create_token_account_and_mint_to_with_owner(&keeper.pubkey(), 1.0)
        .await
        .key;

    let collateral = match (p.max_slippage, p.sells_fixed) {
        (None, _) => None,
        (Some(_), false) => Some(sol.clone()),
        (Some(_), true) => Some(test_f.get_bank(&BankMint::Fixed).clone()),
    };
    let sold_mint = &collateral.as_ref().unwrap_or(sol).mint;
    let keeper_collateral = sold_mint
        .create_empty_token_account_with_owner(&keeper.pubkey())
        .await
        .key;

    let order = account_f.borrow_order_pda(usdc.key);
    let fx = BorrowOrderFixture {
        test_f,
        account_f,
        order,
        keeper,
        keeper_usdc,
        keeper_collateral,
        collateral,
        owner_usdc,
        destinations,
        now: BASE_TS,
    };
    if p.sells_fixed {
        let fixed = fx.fixed();
        let own = fixed.mint.create_token_account_and_mint_to(500.0).await;
        fx.account_f
            .try_bank_deposit(own.key, fixed, 500.0, None)
            .await?;
    }
    if p.owes > 0.0 {
        fx.user_borrows(p.owes).await?;
    }
    if p.holds > 0.0 {
        fx.user_tops_up_destination(p.holds).await?;
    }
    fx.place(&p).await?;
    Ok(fx)
}

impl BorrowOrderFixture {
    pub fn usdc(&self) -> &BankFixture {
        self.test_f.get_bank(&BankMint::Usdc)
    }

    pub fn sol(&self) -> &BankFixture {
        self.test_f.get_bank(&BankMint::Sol)
    }

    pub fn dst(&self) -> &BankFixture {
        &self.destinations[0]
    }

    pub async fn advance(&mut self, seconds: i64) {
        self.now += seconds;
        pin_clock(&self.test_f, self.now).await;
    }

    pub async fn process(
        &self,
        ixs: &[Instruction],
        signer: &Keypair,
    ) -> Result<(), BanksClientError> {
        // A retry of a rejected fill builds a byte-identical message; a forced-fresh blockhash keeps
        // its signature distinct so the banks server doesn't dedup it as a replay.
        let blockhash = self
            .test_f
            .context
            .borrow_mut()
            .get_new_latest_blockhash()
            .await
            .unwrap();
        let tx =
            Transaction::new_signed_with_payer(ixs, Some(&signer.pubkey()), &[signer], blockhash);
        self.test_f.banks_client().process_transaction(tx).await
    }

    pub fn payer(&self) -> Keypair {
        self.test_f.context.borrow().payer.insecure_clone()
    }

    /// Add `lamports` to the account's fee pool, which pays the order's tips.
    pub async fn top_up_fee_pool(&self, lamports: u64) -> Result<(), BanksClientError> {
        let payer = self.payer();
        let top_up = self
            .account_f
            .make_top_up_rebalance_fee_pool_ix(payer.pubkey(), lamports)
            .await;
        self.process(&[top_up], &payer).await
    }

    pub async fn tx_fee(&self) -> u64 {
        let blockhash = self.test_f.get_latest_blockhash().await;
        let message = Transaction::new_signed_with_payer(
            &[self.start_open_ix()],
            Some(&self.keeper.pubkey()),
            &[&self.keeper],
            blockhash,
        )
        .message;
        self.test_f
            .banks_client()
            .get_fee_for_message(message)
            .await
            .unwrap()
            .unwrap()
    }

    pub async fn lamports(&self, key: Pubkey) -> u64 {
        self.test_f.banks_client().get_balance(key).await.unwrap()
    }

    async fn place(&self, p: &Params) -> Result<(), BanksClientError> {
        self.place_on(self.usdc().key, p).await
    }

    pub async fn place_on(&self, bank: Pubkey, p: &Params) -> Result<(), BanksClientError> {
        let listed: Vec<Pubkey> = self.destinations.iter().map(|b| b.key).collect();
        self.place_listing(bank, &listed, p).await
    }

    /// A wallet order with no bank listed, a borrow order with one, a reverse order with more.
    pub async fn place_listing(
        &self,
        bank: Pubkey,
        listed: &[Pubkey],
        p: &Params,
    ) -> Result<(), BanksClientError> {
        let group_f = &self.test_f.marginfi_group;
        let (amount, open_below_apr) = (usdc(p.amount), Some(p.open_below));
        let (cooldown_seconds, window_seconds) = (Some(p.cooldown), Some(p.window));
        let (close_above_apr, keeper_tip) = (p.close_above, Some(p.keeper_tip));
        let (open_above_spread, close_below_spread) = (p.open_spread, p.close_spread);
        let fill_to_health = p.fill_to_health.then_some(true);
        let ix = match listed {
            [] => self.account_f.make_place_wallet_borrow_order_ix(
                group_f,
                bank,
                self.collateral.as_ref().map(|bank| bank.key),
                marginfi::instruction::MarginfiAccountPlaceWalletBorrowOrder {
                    amount,
                    open_below_apr,
                    close_above_apr,
                    cooldown_seconds,
                    window_seconds,
                    keeper_tip,
                    max_slippage: p.max_slippage,
                    fill_to_health,
                },
            ),
            [destination] => self.account_f.make_place_borrow_order_ix(
                group_f,
                bank,
                *destination,
                marginfi::instruction::MarginfiAccountPlaceBorrowOrder {
                    amount,
                    open_below_apr,
                    close_above_apr,
                    cooldown_seconds,
                    window_seconds,
                    keeper_tip,
                    open_above_spread,
                    close_below_spread,
                    fill_to_health,
                },
            ),
            _ => self.account_f.make_place_reverse_borrow_order_ix(
                group_f,
                bank,
                self.usdc().mint.key,
                listed,
                marginfi::instruction::MarginfiAccountPlaceReverseBorrowOrder {
                    amount,
                    open_below_apr,
                    close_above_apr,
                    cooldown_seconds,
                    window_seconds,
                    keeper_tip,
                    open_above_spread,
                    close_below_spread,
                    fill_to_health,
                    min_improvement: p.min_improvement.map(WrappedI80F48::from),
                    rebalance_cooldown_seconds: p.rebalance_cooldown,
                },
            ),
        };
        self.process(&[ix], &self.payer()).await
    }

    pub async fn update(
        &self,
        amount: Option<u64>,
        close_above_apr: Option<u32>,
    ) -> Result<(), BanksClientError> {
        self.update_order(amount, None, close_above_apr).await
    }

    pub async fn set_levels(
        &self,
        open_below_apr: Option<u32>,
        close_above_apr: Option<u32>,
    ) -> Result<(), BanksClientError> {
        self.update_order(None, open_below_apr, close_above_apr)
            .await
    }

    async fn update_order(
        &self,
        amount: Option<u64>,
        open_below_apr: Option<u32>,
        close_above_apr: Option<u32>,
    ) -> Result<(), BanksClientError> {
        let args = marginfi::instruction::MarginfiAccountUpdateBorrowOrder {
            amount,
            open_below_apr,
            close_above_apr,
            ..no_update()
        };
        self.update_with(args, self.own_rebalance_order()).await
    }

    /// Set the order's open and close spreads; a zero removes one.
    pub async fn set_spreads(
        &self,
        open_above_spread: Option<u32>,
        close_below_spread: Option<u32>,
    ) -> Result<(), BanksClientError> {
        let args = marginfi::instruction::MarginfiAccountUpdateBorrowOrder {
            open_above_spread,
            close_below_spread,
            ..no_update()
        };
        self.update_with(args, self.own_rebalance_order()).await
    }

    /// Update the order, passing `rebalance_order` as the one it was placed with.
    pub async fn update_with(
        &self,
        args: marginfi::instruction::MarginfiAccountUpdateBorrowOrder,
        rebalance_order: Option<Pubkey>,
    ) -> Result<(), BanksClientError> {
        self.update_naming(args, rebalance_order, &[]).await
    }

    /// [`Self::update_with`], with `banks` replacing the ones the order names.
    pub async fn update_naming(
        &self,
        args: marginfi::instruction::MarginfiAccountUpdateBorrowOrder,
        rebalance_order: Option<Pubkey>,
        banks: &[Pubkey],
    ) -> Result<(), BanksClientError> {
        let ix = self.account_f.make_update_borrow_order_ix(
            self.order,
            self.usdc().key,
            rebalance_order,
            banks,
            args,
        );
        self.process(&[ix], &self.payer()).await
    }

    /// Replace the banks the order names: its destinations, or a wallet order's collateral bank.
    pub async fn set_banks(&self, banks: &[Pubkey]) -> Result<(), BanksClientError> {
        self.update_naming(no_update(), self.own_rebalance_order(), banks)
            .await
    }

    pub async fn cancel(&self) -> Result<(), BanksClientError> {
        self.remove_with(self.own_rebalance_order(), true).await
    }

    /// Close the order, whatever it holds.
    pub async fn close_order(&self) -> Result<(), BanksClientError> {
        self.remove_with(self.own_rebalance_order(), false).await
    }

    /// Cancel the order, or with `cancel` unset close it, passing `rebalance_order` as the one it
    /// was placed with.
    pub async fn remove_with(
        &self,
        rebalance_order: Option<Pubkey>,
        cancel: bool,
    ) -> Result<(), BanksClientError> {
        let payer = self.payer();
        let ix = self.account_f.make_close_borrow_order_ix(
            self.order,
            rebalance_order,
            payer.pubkey(),
            cancel,
        );
        self.process(&[ix], &payer).await
    }

    /// The account's rebalance order for USDC, which a reverse order is placed with.
    pub fn rebalance_order(&self) -> Pubkey {
        self.account_f.rebalance_order_pda(self.usdc().mint.key)
    }

    /// The rebalance order the fixture's own order was placed with, if it is a reverse order.
    fn own_rebalance_order(&self) -> Option<Pubkey> {
        (self.destinations.len() > 1).then(|| self.rebalance_order())
    }

    pub async fn rebalance_order_state(&self) -> RebalanceOrder {
        self.test_f
            .load_and_deserialize::<RebalanceOrder>(&self.rebalance_order())
            .await
    }

    /// The keeper's rebalance out of `from` into each listed bank of `into`. `whole` closes the
    /// source balance, and `end` is given `borrow_order` as the order holding the rebalance order.
    pub async fn rebalance_ixs(
        &self,
        from: &BankFixture,
        into: &[(&BankFixture, f64)],
        whole: bool,
        borrow_order: Option<Pubkey>,
    ) -> Vec<Instruction> {
        let listed = self.rebalance_order_state().await;
        let listed = &listed.allowed_banks[..listed.allowed_bank_count as usize];
        let ref_banks: Vec<RebalanceBankMeta> = listed
            .iter()
            .map(|bank| self.priced_bank_meta(*bank))
            .collect();
        let index_of = |bank: &BankFixture| {
            let index = listed.iter().position(|key| *key == bank.key);
            index.unwrap() as u8
        };
        let moves = into
            .iter()
            .map(|(to, ui)| rebalance_move(index_of(from), index_of(to), *ui))
            .collect();

        let seq = self.account_f.load().await.rebalance_execution_seq;
        let record = record_pda_at(self.account_f.key, seq);
        let keeper = self.keeper.pubkey();
        let mut ixs = vec![
            self.account_f
                .make_rebalance_start_ix(
                    ref_banks.clone(),
                    moves,
                    seq,
                    self.rebalance_order(),
                    record,
                    keeper,
                    keeper,
                )
                .await,
        ];
        let total: f64 = into.iter().map(|(_, ui)| ui).sum();
        ixs.push(
            self.account_f
                .make_withdraw_ix_with_authority(
                    self.keeper_usdc,
                    from,
                    total,
                    whole.then_some(true),
                    keeper,
                )
                .await,
        );
        for (to, ui) in into {
            ixs.push(self.deposit_ix(to, *ui).await);
        }
        // The health set holds the listed banks the account has a balance in once the legs land.
        let account = self.account_f.load().await;
        let held_after = |bank: &Pubkey| {
            into.iter().any(|(to, _)| to.key == *bank)
                || (account.lending_account.get_balance(bank).is_some()
                    && !(whole && *bank == from.key))
        };
        let emptied = listed.iter().copied().filter(|b| !held_after(b)).collect();
        ixs.push(
            self.account_f
                .make_rebalance_end_ix_observing(
                    ref_banks,
                    emptied,
                    vec![],
                    self.rebalance_order(),
                    borrow_order,
                    record,
                    keeper,
                )
                .await,
        );
        ixs
    }

    /// The keeper moves the order's whole deposit of `ui` USDC from `from` into `to`.
    pub async fn rebalance(
        &self,
        from: &BankFixture,
        to: &BankFixture,
        ui: f64,
    ) -> Result<(), BanksClientError> {
        let ixs = self
            .rebalance_ixs(from, &[(to, ui)], true, Some(self.order))
            .await;
        self.process(&ixs, &self.keeper).await
    }

    fn start_ix(&self, asset_bank: Option<Pubkey>, open: bool) -> Instruction {
        self.account_f.make_start_borrow_order_fill_ix(
            self.test_f.marginfi_group.key,
            self.order,
            self.usdc().key,
            asset_bank,
            self.keeper.pubkey(),
            open,
            vec![],
        )
    }

    fn first_destination(&self) -> Option<Pubkey> {
        self.destinations.first().map(|b| b.key)
    }

    pub fn start_open_ix(&self) -> Instruction {
        self.start_open_ix_into(self.first_destination())
    }

    pub fn start_open_ix_into(&self, destination: Option<Pubkey>) -> Instruction {
        self.start_ix(destination, true)
    }

    pub fn start_close_ix(&self) -> Instruction {
        self.start_close_ix_from(self.first_destination())
    }

    pub fn start_close_ix_from(&self, destination: Option<Pubkey>) -> Instruction {
        self.start_ix(destination, false)
    }

    pub async fn borrow_ix_for(
        &self,
        account: &MarginfiAccountFixture,
        bank: &BankFixture,
        destination: Pubkey,
        ui: f64,
    ) -> Instruction {
        account
            .make_borrow_ix_with_authority(destination, bank, ui, self.keeper.pubkey())
            .await
    }

    pub async fn borrow_ix(&self, bank: &BankFixture, destination: Pubkey, ui: f64) -> Instruction {
        self.borrow_ix_for(&self.account_f, bank, destination, ui)
            .await
    }

    pub async fn deposit_ix(&self, bank: &BankFixture, ui: f64) -> Instruction {
        self.account_f
            .make_deposit_ix_with_authority(self.keeper_usdc, bank, ui, None, self.keeper.pubkey())
            .await
    }

    pub async fn withdraw_ix(&self, bank: &BankFixture, ui: f64) -> Instruction {
        self.account_f
            .make_withdraw_ix_with_authority(self.keeper_usdc, bank, ui, None, self.keeper.pubkey())
            .await
    }

    pub async fn repay_ix(&self, bank: &BankFixture, ui: f64, all: bool) -> Instruction {
        self.account_f
            .make_repay_ix_with_authority(
                self.keeper_usdc,
                bank,
                ui,
                all.then_some(true),
                self.keeper.pubkey(),
            )
            .await
    }

    /// `opened` and `closed` are the balances the legs create or empty mid-transaction, which the
    /// health set has to include or leave out.
    async fn end_ix(
        &self,
        open: bool,
        destination: Option<Pubkey>,
        opened: Vec<Pubkey>,
        closed: Vec<Pubkey>,
    ) -> Instruction {
        // `end` prices the destination alone.
        let priced = destination.into_iter().collect();
        self.end_ix_pricing(open, destination, opened, closed, priced)
            .await
    }

    /// [`Self::end_ix`] with the blocks of the `priced` banks ahead of the health set.
    async fn end_ix_pricing(
        &self,
        open: bool,
        destination: Option<Pubkey>,
        opened: Vec<Pubkey>,
        closed: Vec<Pubkey>,
        priced: Vec<Pubkey>,
    ) -> Instruction {
        let priced: Vec<RebalanceBankMeta> = priced
            .into_iter()
            .map(|bank| self.priced_bank_meta(bank))
            .collect();
        self.account_f
            .make_end_borrow_order_fill_ix(
                self.test_f.marginfi_group.key,
                self.order,
                self.usdc().key,
                destination,
                self.keeper.pubkey(),
                open,
                &priced,
                opened,
                closed,
            )
            .await
    }

    /// The block an `end` reads to price `bank`: the bank, then its oracle. The fixed-price bank
    /// has none.
    pub fn priced_bank_meta(&self, bank: Pubkey) -> RebalanceBankMeta {
        let feed = if bank == self.fixed().key {
            return RebalanceBankMeta::new(bank, vec![]);
        } else if bank == self.sol().key {
            PYTH_SOL_FEED
        } else {
            PYTH_USDC_FEED
        };
        let oracle = get_oracle_id_from_feed_id(feed).unwrap_or(feed);
        RebalanceBankMeta::new(bank, vec![AccountMeta::new_readonly(oracle, false)])
    }

    pub async fn end_open_ix(&self, opened: Vec<Pubkey>) -> Instruction {
        self.end_open_ix_into(self.first_destination(), opened)
            .await
    }

    pub async fn end_open_ix_into(
        &self,
        destination: Option<Pubkey>,
        opened: Vec<Pubkey>,
    ) -> Instruction {
        self.end_ix(true, destination, opened, vec![]).await
    }

    /// An open's `end` that passes the blocks of the `priced` banks, whatever the fill needs.
    pub async fn end_open_ix_pricing(
        &self,
        destination: Pubkey,
        opened: Vec<Pubkey>,
        priced: Vec<Pubkey>,
    ) -> Instruction {
        self.end_ix_pricing(true, Some(destination), opened, vec![], priced)
            .await
    }

    pub async fn end_close_ix(&self, closed: Vec<Pubkey>) -> Instruction {
        self.end_ix(false, self.first_destination(), vec![], closed)
            .await
    }

    pub async fn fill(&self, ui_amount: f64) -> Result<(), BanksClientError> {
        self.fill_native(usdc(ui_amount)).await
    }

    pub async fn fill_native(&self, amount: u64) -> Result<(), BanksClientError> {
        self.fill_native_into(self.destinations.first(), amount)
            .await
    }

    /// A fill that deposits `ui_amount` into `destination`, one of the listed banks.
    pub async fn fill_into(
        &self,
        destination: &BankFixture,
        ui_amount: f64,
    ) -> Result<(), BanksClientError> {
        self.fill_native_into(Some(destination), usdc(ui_amount))
            .await
    }

    async fn fill_native_into(
        &self,
        destination: Option<&BankFixture>,
        amount: u64,
    ) -> Result<(), BanksClientError> {
        let usdc = self.usdc();
        let ui = amount as f64 / 1e6;
        let destination_key = destination.map(|b| b.key);
        let mut ixs = vec![self.start_open_ix_into(destination_key)];
        let mut opened = vec![usdc.key];
        match destination {
            Some(dst) => {
                ixs.push(self.borrow_ix(usdc, self.keeper_usdc, ui).await);
                ixs.push(self.deposit_ix(dst, ui).await);
                opened.push(dst.key);
            }
            None => ixs.push(self.borrow_ix(usdc, self.owner_usdc, ui).await),
        }
        ixs.push(self.end_open_ix_into(destination_key, opened).await);
        self.process(&ixs, &self.keeper).await
    }

    /// Withdraw `ui` USDC from the destination and repay it, or the whole debt with `all`.
    pub async fn close(&self, ui: f64, all: bool) -> Result<(), BanksClientError> {
        self.close_from(self.dst(), ui, all).await
    }

    /// The same close, withdrawing from `destination`.
    pub async fn close_from(
        &self,
        destination: &BankFixture,
        ui: f64,
        all: bool,
    ) -> Result<(), BanksClientError> {
        let usdc = self.usdc();
        let closed = if all { vec![usdc.key] } else { vec![] };
        let mut start = self.start_close_ix_from(Some(destination.key));
        // A close on the spread reads what the destination pays from its block.
        if self.order_state().await.close_below_spread > 0 {
            self.priced_bank_meta(destination.key)
                .append_to(&mut start.accounts);
        }
        let ixs = [
            start,
            self.withdraw_ix(destination, ui).await,
            self.repay_ix(usdc, ui, all).await,
            self.end_ix(false, Some(destination.key), vec![], closed)
                .await,
        ];
        self.process(&ixs, &self.keeper).await
    }

    /// The bank whose deposit the order's close sells.
    pub fn sold(&self) -> &BankFixture {
        self.collateral.as_ref().unwrap()
    }

    /// A close that sells collateral: withdraw `sold` of its atoms to the keeper (all with
    /// `sell_all`) and repay `repaid` USDC atoms of the keeper's own (the debt with `repay_all`).
    pub async fn sell_close_ixs(
        &self,
        sold: u64,
        sell_all: bool,
        repaid: u64,
        repay_all: bool,
    ) -> Vec<Instruction> {
        let (usdc, collateral) = (self.usdc(), self.sold());
        let keeper = self.keeper.pubkey();
        let mut start = self.start_close_ix_from(Some(collateral.key));
        start.accounts.extend(
            self.account_f
                .load_observation_account_metas(vec![], vec![])
                .await,
        );
        let decimals = collateral.mint.mint.decimals as i32;
        let withdraw = self
            .account_f
            .make_withdraw_ix_with_authority(
                self.keeper_collateral,
                collateral,
                sold as f64 / 10f64.powi(decimals),
                sell_all.then_some(true),
                keeper,
            )
            .await;
        let repay = self.repay_ix(usdc, repaid as f64 / 1e6, repay_all).await;
        let mut closed = Vec::new();
        if sell_all {
            closed.push(collateral.key);
        }
        if repay_all {
            closed.push(usdc.key);
        }
        let end = self
            .end_ix_pricing(
                false,
                Some(collateral.key),
                vec![],
                closed,
                vec![collateral.key, usdc.key],
            )
            .await;
        vec![start, withdraw, repay, end]
    }

    /// [`Self::sell_close_ixs`] of part of the collateral, sent by the keeper.
    pub async fn sell_close(
        &self,
        sold: u64,
        repaid: u64,
        repay_all: bool,
    ) -> Result<(), BanksClientError> {
        let ixs = self.sell_close_ixs(sold, false, repaid, repay_all).await;
        self.process(&ixs, &self.keeper).await
    }

    /// The debt shares a repay leg of `repaid` USDC atoms retires.
    pub async fn shares_repaid_by(&self, repaid: u64) -> I80F48 {
        let bank = self.usdc().load().await;
        bank.get_liability_shares(I80F48::from_num(repaid)).unwrap()
    }

    /// What a repay leg of USDC atoms pays down, as the close reads it off the shares.
    pub async fn paid(&self) -> impl Fn(u64) -> I80F48 {
        let bank = self.usdc().load().await;
        move |repaid| {
            let shares = bank.get_liability_shares(I80F48::from_num(repaid)).unwrap();
            bank.get_liability_amount(shares).unwrap()
        }
    }

    pub async fn paid_by(&self, repaid: u64) -> I80F48 {
        self.paid().await(repaid)
    }

    /// The fewest USDC atoms a close may repay when the order's source can cover `reachable`.
    pub async fn least_repay(&self, reachable: I80F48) -> u64 {
        let floor = I80F48::from_num(self.order_state().await.close_floor(reachable));
        let dust = I80F48::from_num(BORROW_ORDER_FILL_DUST_ATOMS);
        let paid = self.paid().await;
        let mut repaid = (floor - dust).to_num::<u64>();
        while paid(repaid) + dust < floor {
            repaid += 1;
        }
        repaid
    }

    /// The worth of atoms of the collateral at `price`.
    async fn sold_value_at(&self, price: I80F48) -> impl Fn(u64) -> I80F48 {
        let bank = self.sold().load().await;
        move |atoms| {
            let shares = bank.get_asset_shares(I80F48::from_num(atoms)).unwrap();
            let amount = bank.get_asset_amount(shares).unwrap();
            calc_value(amount, price, bank.mint_decimals, None).unwrap()
        }
    }

    /// The worth of atoms of the collateral at the high end of its price band.
    pub async fn sold_value(&self) -> impl Fn(u64) -> I80F48 {
        let price = self.sold().get_price_biased(Some(PriceBias::High)).await;
        self.sold_value_at(price).await
    }

    /// The worth of `paid` USDC atoms at the low end of the USDC price band.
    pub async fn paid_value(&self, paid: I80F48) -> I80F48 {
        let price = self.usdc().get_price_biased(Some(PriceBias::Low)).await;
        calc_value(paid, price, 6, None).unwrap()
    }

    /// The most collateral atoms a close may sell for a payment of USDC atoms, with the collateral
    /// priced at `sold_price` and USDC at `paid_price`.
    pub async fn sale_allowance_at(
        &self,
        sold_price: I80F48,
        paid_price: I80F48,
    ) -> impl Fn(I80F48) -> u64 {
        let order = self.order_state().await;
        let value_of = self.sold_value_at(sold_price).await;
        move |paid| {
            let paid_value = calc_value(paid, paid_price, 6, None).unwrap();
            let allowance = order.collateral_allowance(paid_value).unwrap();
            let (mut lo, mut hi) = (0u64, 1u64);
            while value_of(hi) <= allowance {
                hi *= 2;
            }
            while lo < hi {
                let mid = lo + (hi - lo).div_ceil(2);
                if value_of(mid) <= allowance {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            lo
        }
    }

    /// [`Self::sale_allowance_at`] the prices a close reads: the collateral's high, USDC's low.
    pub async fn sale_allowance_model(&self) -> impl Fn(I80F48) -> u64 {
        let sold_price = self.sold().get_price_biased(Some(PriceBias::High)).await;
        let paid_price = self.usdc().get_price_biased(Some(PriceBias::Low)).await;
        self.sale_allowance_at(sold_price, paid_price).await
    }

    pub async fn sale_allowance(&self, paid: I80F48) -> u64 {
        self.sale_allowance_model().await(paid)
    }

    /// The fixture naming the borrower's SOL, or the fixed-price bank, as the bank a close sells.
    pub fn with_collateral(mut self, sol: bool) -> Self {
        let bank = if sol { self.sol() } else { self.fixed() };
        self.collateral = Some(bank.clone());
        self
    }

    /// What the account holds in the collateral bank, in its mint's atoms.
    pub async fn collateral_held(&self) -> I80F48 {
        self.deposited_in(self.sold()).await
    }

    pub async fn keeper_collateral_balance(&self) -> u64 {
        balance_of(self.test_f.context.clone(), self.keeper_collateral).await
    }

    /// Give the keeper `ui` USDC of its own to repay with.
    pub async fn fund_keeper_usdc(&self, ui: f64) {
        let mut mint = self.usdc().mint.clone();
        mint.mint_to(&self.keeper_usdc, ui).await;
    }

    async fn sync(&self) {
        self.test_f
            .marginfi_group
            .try_pulse_bank_price_cache(self.usdc())
            .await
            .unwrap();
    }

    /// Set `bank`'s origination fee, as a fraction of each borrow.
    pub async fn set_origination_fee(
        &self,
        bank: &BankFixture,
        fee: I80F48,
    ) -> Result<(), BanksClientError> {
        self.test_f
            .marginfi_group
            .try_lending_pool_configure_bank_interest_only(
                bank,
                InterestRateConfigOpt {
                    protocol_origination_fee: Some(fee.into()),
                    ..Default::default()
                },
            )
            .await
    }

    /// Charge `rate` on debt tagged `liability_tag` against what sits in `bank`, tagged `tag`.
    async fn price_collateral(
        &self,
        bank: &BankFixture,
        tag: u16,
        liability_tag: u16,
        rate: u32,
    ) -> Result<(), BanksClientError> {
        let group_f = &self.test_f.marginfi_group;
        group_f
            .try_configure_group_premium(PremiumEntry {
                collateral_tag: tag,
                liability_tag,
                rate,
            })
            .await?;
        let active = bank.load().await.flags & PREMIUM_ACTIVE != 0;
        group_f.try_configure_bank_premium(bank, tag, active).await
    }

    /// Charge `rate` on USDC borrowed against what sits in the destination bank.
    pub async fn price_destination_collateral(&self, rate: u32) -> Result<(), BanksClientError> {
        self.price_listed_collateral(self.dst(), rate).await
    }

    /// Charge `rate` on USDC borrowed against what sits in `bank`, one of the listed banks.
    pub async fn price_listed_collateral(
        &self,
        bank: &BankFixture,
        rate: u32,
    ) -> Result<(), BanksClientError> {
        self.price_collateral(bank, TAG_DESTINATION, TAG_STABLE, rate)
            .await
    }

    /// A lender puts `ui` of `bank`'s token into it.
    pub async fn lend(&self, bank: &BankFixture, ui: f64) -> Result<(), BanksClientError> {
        let lender = self.test_f.create_marginfi_account().await;
        let float = bank.mint.create_token_account_and_mint_to(ui).await;
        lender.try_bank_deposit(float.key, bank, ui, None).await
    }

    /// A lender puts `lent` USDC into `bank` and a third party borrows `borrowed` of it, so the
    /// bank pays a supply rate.
    pub async fn lend_out(
        &self,
        bank: &BankFixture,
        lent: f64,
        borrowed: f64,
    ) -> anyhow::Result<()> {
        self.lend(bank, lent).await?;
        drive_rate(&self.test_f, bank, borrowed, borrowed / 10.0 * 3.0).await
    }

    /// [`Self::lend_out`], then a full window of history at the rate each listed bank now pays, so
    /// a rebalance between them is judged on those rates at once.
    pub async fn lend_out_with_history(
        &self,
        bank: &BankFixture,
        lent: f64,
        borrowed: f64,
    ) -> anyhow::Result<()> {
        self.lend_out(bank, lent, borrowed).await?;
        for listed in &self.destinations {
            self.test_f
                .marginfi_group
                .try_accrue_interest(listed)
                .await?;
            listed.seed_native_rate_history().await;
        }
        Ok(())
    }

    /// The supply rate `bank` pays with `extra` more USDC atoms deposited into it.
    pub async fn supply_rate_with(&self, bank: &BankFixture, extra: u64) -> I80F48 {
        NativeRateModel::new(&bank.load().await)
            .unwrap()
            .rate_at(extra)
            .unwrap()
    }

    /// Charge `rate` on the second debt against what sits in the destination bank.
    pub async fn price_destination_against_second_debt(
        &self,
        rate: u32,
    ) -> Result<(), BanksClientError> {
        self.price_collateral(self.dst(), TAG_DESTINATION, TAG_SECOND_DEBT, rate)
            .await
    }

    pub fn fixed(&self) -> &BankFixture {
        self.test_f.get_bank(&BankMint::Fixed)
    }

    pub fn fixed_low(&self) -> &BankFixture {
        self.test_f.get_bank(&BankMint::FixedLow)
    }

    /// The borrower posts $1,000 of the fixed-price token, which pays `rate` against the second
    /// debt.
    pub async fn user_posts_fixed_collateral(&self, rate: u32) -> anyhow::Result<()> {
        let fixed = self.fixed();
        self.price_collateral(fixed, TAG_FIXED, TAG_SECOND_DEBT, rate)
            .await?;
        let collateral = fixed.mint.create_token_account_and_mint_to(500.0).await;
        self.account_f
            .try_bank_deposit(collateral.key, fixed, 500.0, None)
            .await?;
        Ok(())
    }

    /// The borrower takes a second debt by hand, in the low fixed-price bank with the premium on.
    /// It pays `sol_rate` against SOL.
    pub async fn user_owes_a_second_debt(&self, sol_rate: u32) -> anyhow::Result<()> {
        let fixed_low = self.fixed_low();
        self.price_collateral(self.sol(), TAG_SOL, TAG_SECOND_DEBT, sol_rate)
            .await?;
        self.set_second_debt_premium(true).await?;

        self.lend(fixed_low, 100_000.0).await?;
        let own = fixed_low.mint.create_empty_token_account().await;
        self.account_f
            .try_bank_borrow(own.key, fixed_low, 10_000.0)
            .await?;
        Ok(())
    }

    /// SOL backs USDC and second-debt borrows through emode alone, so the premium's collateral mix
    /// leaves it out.
    pub async fn take_sol_out_of_the_premium_mix(&self) -> anyhow::Result<()> {
        let debts = [self.usdc(), self.fixed_low()];
        self.pair_sol_in_emode(&debts, (0.0, 0.0), (0.8, 0.9)).await
    }

    /// Pair SOL in emode with each of `debts`: it counts at the `paired` initial and maintenance
    /// weights against them, and at the `base` weights otherwise.
    pub async fn pair_sol_in_emode(
        &self,
        debts: &[&BankFixture],
        base: (f64, f64),
        paired: (f64, f64),
    ) -> anyhow::Result<()> {
        let group_f = &self.test_f.marginfi_group;
        group_f
            .try_lending_pool_configure_bank_emode(self.sol(), EMODE_TAG_SOL, &[])
            .await?;
        let entry = EmodeEntry {
            collateral_bank_emode_tag: EMODE_TAG_SOL,
            flags: 0,
            pad0: [0; 5],
            asset_weight_init: I80F48::from_num(paired.0).into(),
            asset_weight_maint: I80F48::from_num(paired.1).into(),
        };
        for bank in debts {
            group_f
                .try_lending_pool_configure_bank_emode(bank, EMODE_TAG_DEBT, &[entry])
                .await?;
        }
        group_f
            .try_lending_pool_configure_bank(
                self.sol(),
                BankConfigOpt {
                    asset_weight_init: Some(I80F48::from_num(base.0).into()),
                    asset_weight_maint: Some(I80F48::from_num(base.1).into()),
                    ..Default::default()
                },
            )
            .await?;
        Ok(())
    }

    /// Leave the borrower under one share in the destination bank: a deposit withdrawn to its last
    /// atom once the bank's shares are worth more than an atom each. Returns the shares left.
    pub async fn leave_dust_in_destination(&mut self) -> anyhow::Result<I80F48> {
        fund_lender(&self.test_f, self.dst()).await?;
        drive_rate(&self.test_f, self.dst(), 500.0, 200.0).await?;
        self.advance(WINDOW).await;
        self.user_tops_up_destination(1.0).await?;
        self.user_withdraws_from_destination(0.999_999).await?;
        let bank = self.dst().load().await;
        let shares_of = |atoms: u64| bank.get_asset_shares(I80F48::from_num(atoms)).unwrap();
        Ok(shares_of(1_000_000) - shares_of(999_999))
    }

    /// The borrower's balance in the destination bank.
    pub async fn destination_balance(&self) -> Option<Balance> {
        let account = self.account_f.load().await;
        account
            .lending_account
            .get_balance(&self.dst().key)
            .copied()
    }

    /// Turn the premium on the second debt's bank on or off.
    pub async fn set_second_debt_premium(&self, active: bool) -> Result<(), BanksClientError> {
        self.test_f
            .marginfi_group
            .try_configure_bank_premium(self.fixed_low(), TAG_SECOND_DEBT, active)
            .await
    }

    /// The premium rate (milli-u32 encoding) the account's second debt pays.
    pub async fn second_debt_premium_rate(&self) -> u32 {
        let account = self.account_f.load().await;
        let balance = account.lending_account.get_balance(&self.fixed_low().key);
        balance.unwrap().premium_rate_snapshot
    }

    /// The premium rate (milli-u32 encoding) the account's debt in `debt` pays once an open of each
    /// size lands. The deposit of a fill into a bank sits in the collateral mix.
    async fn premium_rate_after_fill(&self, debt: &BankFixture) -> impl Fn(u64) -> u32 {
        let group = self.test_f.marginfi_group.load().await;
        let debt = debt.load().await;
        let account = self.account_f.load().await;
        let mut collateral = Vec::new();
        for (bank_f, destination) in [
            (Some(self.sol()), false),
            (Some(self.fixed()), false),
            (self.destinations.first(), true),
        ] {
            let Some(bank_f) = bank_f else { continue };
            let bank = bank_f.load().await;
            // A balance under one share is on neither side, and the mix leaves it out.
            let shares = account
                .lending_account
                .get_balance(&bank_f.key)
                .filter(|b| matches!(b.get_side(), Some(BalanceSide::Assets)))
                .map(|b| I80F48::from(b.asset_shares))
                .unwrap_or(I80F48::ZERO);
            let held = bank.get_asset_amount(shares).unwrap();
            let price = I80F48::from_num(bank_f.get_price().await);
            collateral.push((bank, held, price, destination));
        }
        move |fill| {
            if debt.flags & PREMIUM_ACTIVE == 0 {
                return 0;
            }
            let legs = collateral.iter().map(|(bank, held, price, destination)| {
                let amount = match destination {
                    true => *held + I80F48::from_num(fill),
                    false => *held,
                };
                (
                    bank.premium_collateral_usd(amount, *price).unwrap(),
                    bank.premium_tag,
                )
            });
            group.weighted_premium_rate(legs, debt.premium_tag).unwrap()
        }
    }

    /// The premium APR the account's USDC debt pays once an open of each size lands.
    pub async fn premium_after_fill(&self) -> impl Fn(u64) -> I80F48 {
        let rate = self.premium_rate_after_fill(self.usdc()).await;
        move |fill| u32_to_milli(rate(fill))
    }

    /// The premium rate (milli-u32 encoding) the second debt pays once an open of each size lands.
    pub async fn second_debt_premium_rate_after_fill(&self) -> impl Fn(u64) -> u32 {
        self.premium_rate_after_fill(self.fixed_low()).await
    }

    /// Whether the order may open at each size, at the `premium` that size leaves. A spread is
    /// read off what the first destination has paid and pays with the fill in.
    async fn fits(&self, premium: impl Fn(u64) -> I80F48) -> impl Fn(u64) -> bool {
        let (realized, _) = self.bank_rates().await;
        let order = self.order_state().await;
        let bank = self.usdc().load().await;
        let group = self.test_f.marginfi_group.load().await;
        let supply = match self.destinations.first() {
            Some(destination) if order.has_spread() => Some(self.supply_model(destination).await),
            _ => None,
        };
        move |x| {
            let realized = BorrowOrderRates {
                borrow_apr: realized,
                supply_apr: supply.as_ref().and_then(|(realized, _)| *realized),
            };
            let left = BorrowOrderRates {
                borrow_apr: borrow_rate_at(&bank, &group, x).unwrap(),
                supply_apr: supply.as_ref().map(|(_, model)| model.rate_at(x).unwrap()),
            };
            order.may_open(realized, left, premium(x))
        }
    }

    /// What `bank` has paid its depositors over the order's window, `None` while its readings do
    /// not reach back that far, and its rate model as of now.
    pub async fn supply_model(&self, bank: &BankFixture) -> (Option<I80F48>, NativeRateModel) {
        self.test_f
            .marginfi_group
            .try_accrue_interest(bank)
            .await
            .unwrap();
        let state = bank.load().await;
        let window = self.order_state().await.window_seconds;
        let index = yield_index_of(&state, I80F48::ONE).unwrap();
        let realized = maybe_realized_supply_apr(&state, window, index, self.now).unwrap();
        (realized, NativeRateModel::new(&state).unwrap())
    }

    /// The most an open may take before the order's amount stops it, or the bank's liquidity when
    /// the order fills to health, and the step a search down from there takes.
    async fn open_bound(&self) -> (u64, u64) {
        let order = self.order_state().await;
        if !order.fills_to_health() {
            return (order.remaining(), order.granule());
        }
        let bank = self.usdc().load().await;
        let top: u64 = bank.get_available_liquidity().unwrap().floor().to_num();
        (top, (top / 100).max(1))
    }

    /// The largest open the order's triggers admit at the premium it will pay.
    pub async fn max_fill(&self) -> u64 {
        let fits = self.fits(self.premium_after_fill().await).await;
        let (top, granule) = self.open_bound().await;
        largest_fit(top, granule, fits)
    }

    /// The largest open whose spot rate plus `premium` still prices under the order's level.
    pub async fn max_fill_at(&self, premium: I80F48) -> u64 {
        let fits = self.fits(move |_| premium).await;
        let (top, granule) = self.open_bound().await;
        largest_fit(top, granule, fits)
    }

    /// The smallest open that prices under the order's level at the premium it will pay. More
    /// than one atom only where the fill's own deposit has to dilute the premium first.
    pub async fn min_fill(&self) -> u64 {
        let fits = self.fits(self.premium_after_fill().await).await;
        let (mut lo, mut hi) = (1u64, self.max_fill().await);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if fits(mid) {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        lo
    }

    /// The room an open of each size leaves under the order's health buffer, as the order stands.
    /// A fill that deposits goes into the first destination.
    pub async fn room_by_health(&self) -> impl Fn(u64) -> Option<u64> {
        self.sync().await;
        let order = self.order_state().await;
        let destination = self.destinations.first();
        let state = match destination {
            Some(destination) => {
                let group_f = &self.test_f.marginfi_group;
                group_f.try_accrue_interest(destination).await.unwrap();
                Some(destination.load().await)
            }
            None => None,
        };
        let asset_bank = destination.map(|bank| bank.key);
        let room = self.account_f.open_room_model(order.bank, asset_bank).await;
        move |fill| {
            let booked = match &state {
                Some(state) => state.get_asset_shares(I80F48::from_num(fill)).unwrap(),
                None => I80F48::ZERO,
            };
            room(fill, booked)
        }
    }

    /// [`full_fills`] of the order as it stands.
    pub async fn fills_by_health(&self) -> (u64, u64) {
        let room = self.room_by_health().await;
        let (top, _) = self.open_bound().await;
        full_fills(&self.order_state().await, top, room)
    }

    /// Set SOL's price and its average to `native`, in the oracle's units, with no confidence band.
    pub async fn set_sol_price(&self, native: i64) {
        self.set_sol_price_and_average(native, native).await;
    }

    /// Set SOL's real-time price and the average the initial requirement reads, each in the
    /// oracle's units, with no confidence band.
    pub async fn set_sol_price_and_average(&self, price: i64, average: i64) {
        self.test_f
            .set_pyth_oracle_price_and_ema_native(PYTH_SOL_FEED, price, average, 0, self.now)
            .await;
    }

    /// The account's assets and liabilities at `requirement`, as a health pulse computes them now.
    pub async fn pulsed_health(
        &self,
        requirement: RequirementType,
    ) -> Result<(I80F48, I80F48), BanksClientError> {
        let ix = self.account_f.make_pulse_health_ix().await;
        self.process(&[ix], &self.payer()).await?;
        let cache = self.account_f.load().await.health_cache;
        let (assets, liabilities) = match requirement {
            RequirementType::Initial => (cache.asset_value, cache.liability_value),
            RequirementType::Maintenance => (cache.asset_value_maint, cache.liability_value_maint),
            RequirementType::Equity => (cache.asset_value_equity, cache.liability_value_equity),
        };
        Ok((assets.into(), liabilities.into()))
    }

    /// The bank's realized borrow APR over the order's window and its spot rate, both as of now.
    pub async fn bank_rates(&self) -> (I80F48, I80F48) {
        self.sync().await;
        let order = self.order_state().await;
        let bank = self.usdc().load().await;
        let group = self.test_f.marginfi_group.load().await;
        let realized = realized_borrow_apr(
            &bank,
            order.window_seconds,
            debt_index_of(&bank, I80F48::ONE).unwrap(),
            self.now,
        )
        .unwrap();
        (realized, borrow_rate_at(&bank, &group, 0).unwrap())
    }

    /// The variable-borrow premium APR the account pays on its USDC debt.
    pub async fn premium_apr(&self) -> I80F48 {
        let account = self.account_f.load().await;
        let (key, bank) = (self.usdc().key, self.usdc().load().await);
        account
            .lending_account
            .get_balance(&key)
            .and_then(|b| b.premium_apr(&key, &bank))
            .unwrap_or(I80F48::ZERO)
    }

    /// The borrower takes `ui` USDC by hand, outside the order.
    pub async fn user_borrows(&self, ui: f64) -> Result<(), BanksClientError> {
        self.account_f
            .try_bank_borrow(self.owner_usdc, self.usdc(), ui)
            .await
    }

    /// The borrower takes `ui` of the fixed-price token by hand: a debt outside the order's bank,
    /// worth $2 a token.
    pub async fn user_borrows_fixed(&self, ui: f64) -> Result<(), BanksClientError> {
        let fixed = self.fixed();
        self.lend(fixed, 2.0 * ui).await?;
        let own = fixed.mint.create_empty_token_account().await;
        self.account_f.try_bank_borrow(own.key, fixed, ui).await
    }

    pub async fn owner_usdc_balance(&self) -> u64 {
        balance_of(self.test_f.context.clone(), self.owner_usdc).await
    }

    pub async fn order_state(&self) -> BorrowOrder {
        self.account_f.load_borrow_order(self.order).await
    }

    /// The order tag and tag type on the account's balance in `bank`.
    pub async fn order_tag(&self, bank: Pubkey) -> (u16, u8) {
        let account = self.account_f.load().await;
        let balance = account.lending_account.get_balance(&bank).unwrap();
        (balance.tag, balance.tag_type)
    }

    /// The account's USDC debt as of now, and its shares.
    pub async fn debt(&self) -> (I80F48, I80F48) {
        self.sync().await;
        let account = self.account_f.load().await;
        let bank = self.usdc().load().await;
        let shares = account
            .lending_account
            .liability_shares_in(&self.usdc().key);
        (bank.get_liability_amount(shares).unwrap(), shares)
    }

    pub async fn user_withdraws_from_destination(&self, ui: f64) -> Result<(), BanksClientError> {
        let own = self.usdc().mint.create_empty_token_account().await.key;
        self.account_f
            .try_bank_withdraw(own, self.dst(), ui, None)
            .await
    }

    /// The borrower withdraws by hand all they hold in `bank`, one of the listed banks.
    pub async fn user_empties(&self, bank: &BankFixture) -> Result<(), BanksClientError> {
        let own = self.usdc().mint.create_empty_token_account().await.key;
        self.account_f
            .try_bank_withdraw(own, bank, 0.0, Some(true))
            .await
    }

    pub async fn user_tops_up_destination(&self, ui: f64) -> Result<(), BanksClientError> {
        self.user_tops_up(self.dst(), ui).await
    }

    /// The borrower deposits `ui` USDC of their own into `bank`.
    pub async fn user_tops_up(&self, bank: &BankFixture, ui: f64) -> Result<(), BanksClientError> {
        let own = self.usdc().mint.create_token_account_and_mint_to(ui).await;
        self.account_f
            .try_bank_deposit(own.key, bank, ui, None)
            .await
    }

    pub async fn deposited(&self) -> I80F48 {
        self.deposited_in(self.dst()).await
    }

    /// What the account holds in `bank`, one of the listed banks.
    pub async fn deposited_in(&self, bank: &BankFixture) -> I80F48 {
        let account = self.account_f.load().await;
        let shares = account.lending_account.asset_shares_in(&bank.key);
        bank.load().await.get_asset_amount(shares).unwrap()
    }

    /// What `filled` reads after repaying `repaid` USDC.
    pub async fn filled_after_repaying(&self, repaid: u64) -> u64 {
        let order = self.order_state().await;
        let bank = self.usdc().load().await;
        let repaid_shares = bank.get_liability_shares(I80F48::from_num(repaid)).unwrap();
        let held = I80F48::from(order.liability_shares);
        let principal = I80F48::from_num(order.filled) * ((held - repaid_shares) / held);
        principal.round().to_num::<u64>()
    }

    /// A close that repays `ui` USDC out of the keeper's own float and withdraws nothing.
    pub async fn close_from_own_funds(&self, ui: f64) -> Result<(), BanksClientError> {
        let ixs = [
            self.start_close_ix(),
            self.repay_ix(self.usdc(), ui, false).await,
            self.end_close_ix(vec![]).await,
        ];
        self.process(&ixs, &self.keeper).await
    }

    /// A third party borrows `fraction` of the float, funded to repay in full later.
    pub async fn spike_utilization(
        &self,
        fraction: f64,
    ) -> anyhow::Result<(MarginfiAccountFixture, Pubkey)> {
        let usdc = self.usdc();
        let driver = self.test_f.create_marginfi_account().await;
        let driver_sol = self
            .sol()
            .mint
            .create_token_account_and_mint_to(3_000.0)
            .await;
        driver
            .try_bank_deposit(driver_sol.key, self.sol(), 3_000.0, None)
            .await?;
        let driver_usdc = usdc.mint.create_token_account_and_mint_to(FLOAT).await;
        driver
            .try_bank_borrow(driver_usdc.key, usdc, FLOAT * fraction)
            .await?;
        Ok((driver, driver_usdc.key))
    }

    /// Tag the account for liquidation by leaving `collateral` nearly weightless for the one
    /// instruction, so it is healthy again once the weights are back.
    pub async fn tag_for_liquidation(&self, collateral: &[&BankFixture]) -> anyhow::Result<()> {
        let group_f = &self.test_f.marginfi_group;
        let weightless = I80F48::from_num(0.01).into();
        let mut weights = Vec::with_capacity(collateral.len());
        for bank in collateral {
            let config = bank.load().await.config;
            weights.push((config.asset_weight_init, config.asset_weight_maint));
            group_f
                .try_lending_pool_configure_bank(
                    bank,
                    BankConfigOpt {
                        asset_weight_init: Some(weightless),
                        asset_weight_maint: Some(weightless),
                        ..Default::default()
                    },
                )
                .await?;
        }
        let tag_ix = self.account_f.make_tag_liquidation_record_ix().await;
        self.process(&[tag_ix], &self.payer()).await?;
        for (bank, (init, maint)) in collateral.iter().zip(weights) {
            group_f
                .try_lending_pool_configure_bank(
                    bank,
                    BankConfigOpt {
                        asset_weight_init: Some(init),
                        asset_weight_maint: Some(maint),
                        ..Default::default()
                    },
                )
                .await?;
        }
        Ok(())
    }

    /// Open the round trip, then hold 90% utilization for a window (252% on the test curve).
    pub async fn open_then_spike(&mut self) -> anyhow::Result<(MarginfiAccountFixture, Pubkey)> {
        self.advance(WINDOW).await;
        self.fill(1_000.0).await?;
        self.come_due().await
    }

    /// Hold the borrow bank over the tests' close level for a window.
    pub async fn come_due(&mut self) -> anyhow::Result<(MarginfiAccountFixture, Pubkey)> {
        let driver = self.spike_utilization(0.8).await?;
        self.advance(WINDOW).await;
        Ok(driver)
    }
}
