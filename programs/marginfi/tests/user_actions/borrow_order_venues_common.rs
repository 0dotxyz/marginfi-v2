//! The fixture for borrow orders whose destination banks sit on Kamino, Drift and JupLend: a native
//! bank of the venues' shared mint to borrow from, a keeper, and each venue's legs and blocks.

use super::borrow_order_common::{apr, largest_holding};
use anchor_lang::prelude::Clock;
use drift_mocks::state::MinimalSpotMarket;
use fixed::types::I80F48;
use fixtures::bank::BankFixture;
use fixtures::marginfi_account::RebalanceBankMeta;
use fixtures::prelude::*;
use fixtures::rebalance::{
    process_as_keeper, setup_multi_venue_fixture, MultiVenueFixture, DRIFT_DST_BORROW_DEN,
    DRIFT_DST_BORROW_NUM, VENUE_DEPOSIT_NATIVE,
};
use fixtures::test::DEFAULT_USDC_TEST_BANK_CONFIG;
use juplend_mocks::state::TokenReserve;
use kamino_mocks::state::MinimalReserve;
use marginfi::keeper::{deposit_held, fill_dust, open_rates_at, payable, value_at, FetchedBank};
use marginfi::state::bank::BankImpl;
use marginfi_type_crate::keeper::{
    bank::available_liquidity,
    borrow_order::{premium_apr_after_fill, reachable_from_deposit},
};
use marginfi_type_crate::pdas::derive_juplend_token_reserve;
use marginfi_type_crate::types::{BorrowOrder, PriceBias, WrappedI80F48};
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_program_test::BanksClientError;
use solana_sdk::{
    instruction::{AccountMeta, Instruction},
    pubkey::Pubkey,
    signer::Signer as _,
};

/// What an order borrows and deposits in these tests, in atoms of the venues' shared mint.
pub const AMOUNT: u64 = VENUE_DEPOSIT_NATIVE;
pub const AMOUNT_UI: f64 = 100.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Venue {
    Kamino,
    Drift,
    Juplend,
}

/// A bank an order lists: the fixture's bank on a venue, or a native bank of the same mint.
#[derive(Clone)]
pub enum Listed {
    Venue(Venue),
    Native(BankFixture),
}

pub struct VenueParams {
    pub venues: Vec<Venue>,
    pub close_above: Option<u32>,
    pub amount: u64,
    pub open_below: u32,
    pub open_spread: Option<u32>,
    pub close_spread: Option<u32>,
    /// Fill to the account's health, less the health buffer, whatever `amount` says.
    pub fill_to_health: bool,
}

impl Default for VenueParams {
    fn default() -> Self {
        Self {
            venues: vec![],
            close_above: None,
            amount: AMOUNT,
            open_below: apr(100.0),
            open_spread: None,
            close_spread: None,
            fill_to_health: false,
        }
    }
}

/// An order on a native bank of the multi-venue fixture's mint, with one bank listed, or a
/// reverse order with more.
pub struct VenueFixture {
    pub f: MultiVenueFixture,
    /// The native bank the order borrows from.
    pub bank: BankFixture,
    /// A native bank the borrower and a rate-spiking driver post collateral in.
    pub collateral: BankFixture,
    pub order: Pubkey,
    /// The keeper's token account, with a float that covers a close's rounding.
    pub keeper_token: Pubkey,
    pub listed: Vec<Listed>,
}

pub async fn setup(p: VenueParams) -> anyhow::Result<VenueFixture> {
    let f = setup_multi_venue_fixture().await?;
    let group_f = &f.test_f.marginfi_group;
    let config = *DEFAULT_USDC_TEST_BANK_CONFIG;
    let bank = group_f
        .try_lending_pool_add_bank_with_seed(&f.mint, None, config, 500)
        .await?;
    let collateral = group_f
        .try_lending_pool_add_bank_with_seed(&f.mint, None, config, 501)
        .await?;
    let listed: Vec<Listed> = p.venues.iter().copied().map(Listed::Venue).collect();

    let lender = f.test_f.create_marginfi_account().await;
    let float = f.mint.create_token_account_and_mint_to(10_000.0).await;
    lender
        .try_bank_deposit(float.key, &bank, 10_000.0, None)
        .await?;
    let own = f.mint.create_token_account_and_mint_to(1_000.0).await;
    f.user
        .try_bank_deposit(own.key, &collateral, 1_000.0, None)
        .await?;

    let keeper_token = f
        .mint
        .create_token_account_and_mint_to_with_owner(&f.keeper.pubkey(), 1.0)
        .await
        .key;
    let order = f.user.borrow_order_pda(bank.key);
    let fx = VenueFixture {
        f,
        bank,
        collateral,
        order,
        keeper_token,
        listed,
    };
    fx.place(&p).await?;
    Ok(fx)
}

impl VenueFixture {
    pub fn venue_bank(&self, venue: Venue) -> &BankFixture {
        match venue {
            Venue::Kamino => &self.f.kamino_bank,
            Venue::Drift => &self.f.drift_bank,
            Venue::Juplend => &self.f.juplend_bank,
        }
    }

    fn bank_of<'a>(&'a self, listed: &'a Listed) -> &'a BankFixture {
        match listed {
            Listed::Venue(venue) => self.venue_bank(*venue),
            Listed::Native(bank) => bank,
        }
    }

    async fn place(&self, p: &VenueParams) -> Result<(), BanksClientError> {
        let group_f = &self.f.test_f.marginfi_group;
        let keys: Vec<Pubkey> = self.listed.iter().map(|l| self.bank_of(l).key).collect();
        let (amount, open_below_apr) = (p.amount, p.open_below);
        let ix = match keys[..] {
            [destination] => self.f.user.make_place_borrow_order_ix(
                group_f,
                self.bank.key,
                destination,
                marginfi::instruction::MarginfiAccountPlaceBorrowOrder {
                    amount,
                    open_below_apr: Some(open_below_apr),
                    close_above_apr: p.close_above,
                    keeper_tip: None,
                    open_above_spread: p.open_spread,
                    close_below_spread: p.close_spread,
                    fill_to_health: p.fill_to_health.then_some(true),
                },
            ),
            _ => self.f.user.make_place_reverse_borrow_order_ix(
                group_f,
                self.bank.key,
                self.f.mint.key,
                &keys,
                marginfi::instruction::MarginfiAccountPlaceReverseBorrowOrder {
                    amount,
                    open_below_apr: Some(open_below_apr),
                    close_above_apr: p.close_above,
                    keeper_tip: None,
                    open_above_spread: p.open_spread,
                    close_below_spread: p.close_spread,
                    fill_to_health: p.fill_to_health.then_some(true),
                    min_improvement: Some(WrappedI80F48::from(I80F48::from_num(0.0001))),
                    rebalance_cooldown_seconds: Some(0),
                },
            ),
        };
        TestFixture::process_ixs(self.f.test_f.context.clone(), &[ix]).await
    }

    /// Close the fixture's order, leaving what it borrowed and deposited on the account.
    pub async fn close_order(&self) -> Result<(), BanksClientError> {
        let payer = self.f.test_f.context.borrow().payer.pubkey();
        let ix = self
            .f
            .user
            .make_close_borrow_order_ix(self.order, None, payer, false);
        TestFixture::process_ixs(self.f.test_f.context.clone(), &[ix]).await
    }

    /// Place a wallet order with only a close level, which takes over the account's borrow and
    /// sells its deposit in `venue`'s bank to repay it, at most `max_slippage` over.
    pub async fn place_selling(
        &self,
        venue: Venue,
        close_above: u32,
        max_slippage: u32,
    ) -> Result<(), BanksClientError> {
        let ix = self.f.user.make_place_wallet_borrow_order_ix(
            &self.f.test_f.marginfi_group,
            self.bank.key,
            Some(self.venue_bank(venue).key),
            marginfi::instruction::MarginfiAccountPlaceWalletBorrowOrder {
                amount: u64::MAX,
                open_below_apr: None,
                close_above_apr: Some(close_above),
                keeper_tip: None,
                max_slippage: Some(max_slippage),
                fill_to_health: None,
            },
        );
        TestFixture::process_ixs(self.f.test_f.context.clone(), &[ix]).await
    }

    /// The keeper's close that sells the whole deposit in `venue`'s bank and repays `repaid`
    /// atoms out of its own float.
    pub async fn sell_close(&self, venue: Venue, repaid: u64) -> Result<(), BanksClientError> {
        let (user, keeper) = (&self.f.user, self.f.keeper.pubkey());
        let listed = Listed::Venue(venue);
        let mut ixs = vec![ComputeBudgetInstruction::set_compute_unit_limit(1_400_000)];
        ixs.extend(self.cranks(&listed).await);
        let mut start = self.start_ix(venue, false);
        start
            .accounts
            .extend(user.load_observation_account_metas(vec![], vec![]).await);
        ixs.push(start);
        ixs.push(self.withdraw_ix(venue, None).await);
        ixs.push(
            user.make_repay_ix_with_authority(
                self.keeper_token,
                &self.bank,
                repaid as f64 / 1e6,
                None,
                keeper,
            )
            .await,
        );
        ixs.extend(self.cranks(&listed).await);
        let priced = [
            self.block(&listed, false).await,
            self.block(&Listed::Native(self.bank.clone()), false).await,
        ];
        let closed = vec![self.venue_bank(venue).key];
        ixs.push(self.end_ix(venue, false, &priced, vec![], closed).await);
        self.process(&ixs).await
    }

    /// A listed bank and the accounts that price it as they stand, the form the keeper's readers
    /// take, and the clock. With `rewards`, the accounts its supply rate is read with too.
    pub async fn fetched(&self, listed: &Listed, rewards: bool) -> (FetchedBank, Clock) {
        let block = self.block(listed, rewards).await;
        let fetched = block.fetch(&self.f.test_f.context).await;
        (fetched, self.f.test_f.get_clock().await)
    }

    /// The worth of `shares` of `venue`'s bank at the `bias` end of its price band.
    pub async fn worth(&self, venue: Venue, shares: I80F48, bias: PriceBias) -> I80F48 {
        let (fetched, clock) = self.fetched(&Listed::Venue(venue), false).await;
        let bank = self.venue_bank(venue).load().await;
        let held = bank.get_asset_amount(shares).unwrap();
        value_at(&fetched, held, bias, &clock).unwrap()
    }

    /// The worth of the account's deposit in `venue`'s bank at the high end of its price band.
    pub async fn deposit_value(&self, venue: Venue) -> I80F48 {
        let shares = self.f.asset_shares(self.venue_bank(venue).key).await;
        self.worth(venue, shares, PriceBias::High).await
    }

    /// The worth of a repay leg of each size, in atoms, at the low end of the borrow bank's price
    /// band.
    pub async fn paid_value(&self) -> impl Fn(u64) -> I80F48 {
        let bank = self.bank.load().await;
        let listed = Listed::Native(self.bank.clone());
        let (fetched, clock) = self.fetched(&listed, false).await;
        move |repaid| {
            let shares = bank.get_liability_shares(I80F48::from_num(repaid)).unwrap();
            let owed = bank.get_liability_amount(shares).unwrap();
            value_at(&fetched, owed, PriceBias::Low, &clock).unwrap()
        }
    }

    /// Whether the keeper's readers have an open of `size` atoms into `venue`'s bank meet the
    /// order's triggers.
    pub async fn opens(&self, venue: Venue, size: u64) -> bool {
        let order = self.order_state().await;
        let bank = self.bank.load().await;
        let group = self.f.test_f.marginfi_group.load().await;
        let account = self.f.user.load().await;
        let (destination, clock) = self.fetched(&Listed::Venue(venue), true).await;
        let rates = open_rates_at(&order, &bank, &group, Some(&destination), &clock, size);
        let bank_of = |key: &Pubkey| (*key == order.bank).then_some(&bank);
        let into = Some(self.venue_bank(venue).key);
        let premium = premium_apr_after_fill(&order, into, &account, bank_of, &group, size);
        order.may_open(rates.unwrap(), premium.unwrap())
    }

    /// What `venue` can pay out as it stands, read off its own account.
    pub async fn venue_liquidity(&self, venue: Venue) -> u64 {
        let test_f = &self.f.test_f;
        let venue_key = self.venue_bank(venue).load().await.integration_acc_1;
        match venue {
            Venue::Kamino => {
                let reserve: MinimalReserve = test_f.load_and_deserialize(&venue_key).await;
                reserve.available_amount
            }
            Venue::Drift => {
                let market: MinimalSpotMarket = test_f.load_and_deserialize(&venue_key).await;
                market.available_liquidity().unwrap()
            }
            Venue::Juplend => {
                let reserve_key = derive_juplend_token_reserve(&self.f.mint.key).0;
                let account = test_f.try_load(&reserve_key).await.unwrap().unwrap();
                let size = std::mem::size_of::<TokenReserve>();
                let reserve = bytemuck::from_bytes::<TokenReserve>(&account.data[8..8 + size]);
                reserve.available_liquidity().unwrap()
            }
        }
    }

    /// Leave the Drift market `atoms` of its deposits unborrowed.
    pub async fn leave_drift_available(&self, atoms: u64) {
        let market_key = self.f.drift_bank.load().await.integration_acc_1;
        let market: MinimalSpotMarket = self.f.test_f.load_and_deserialize(&market_key).await;
        let deposits = market.get_deposits().unwrap();
        self.f
            .set_drift_borrow_utilization(deposits - u128::from(atoms), deposits)
            .await;
    }

    /// The most a close can repay from the account's deposit in `venue`'s bank, as the keeper's
    /// readers size it, and the rounding its legs may leave.
    pub async fn reachable(&self, venue: Venue) -> (I80F48, I80F48) {
        let order = self.order_state().await;
        let bank = self.bank.load().await;
        let closable = bank
            .get_liability_amount(order.closable_shares(self.debt_shares().await))
            .unwrap();
        let (fetched, clock) = self.fetched(&Listed::Venue(venue), false).await;
        let shares = self.f.asset_shares(self.venue_bank(venue).key).await;
        let held = deposit_held(&fetched, shares, &clock).unwrap();
        let liquidity = payable(&fetched, I80F48::ZERO, &clock).unwrap();
        (
            reachable_from_deposit(closable, held, liquidity),
            fill_dust(&fetched, &clock).unwrap(),
        )
    }

    pub async fn order_state(&self) -> BorrowOrder {
        self.f.user.load_borrow_order(self.order).await
    }

    pub async fn process(&self, ixs: &[Instruction]) -> Result<(), BanksClientError> {
        process_as_keeper(&self.f.test_f, &self.f.keeper, ixs).await
    }

    /// The block that prices a listed bank: its venue accounts and oracle slice, and with
    /// `rewards` the accounts its rate with a deposit in is read from.
    pub async fn block(&self, listed: &Listed, rewards: bool) -> RebalanceBankMeta {
        let f = &self.f;
        let (block, reward_accounts) = match listed {
            Listed::Venue(Venue::Kamino) => (
                RebalanceBankMeta::new(f.kamino_bank.key, f.kamino_slice().await),
                f.kamino_rewards().await,
            ),
            Listed::Venue(Venue::Drift) => (
                RebalanceBankMeta::new(f.drift_bank.key, f.drift_slice().await),
                vec![],
            ),
            Listed::Venue(Venue::Juplend) => (
                RebalanceBankMeta::with_reserve(
                    f.juplend_bank.key,
                    derive_juplend_token_reserve(&f.mint.key).0,
                    f.juplend_slice().await,
                ),
                f.juplend_rewards().await,
            ),
            Listed::Native(bank) => {
                let oracle = AccountMeta::new_readonly(f.oracle, false);
                (RebalanceBankMeta::new(bank.key, vec![oracle]), vec![])
            }
        };
        if rewards {
            block.with_rewards(reward_accounts)
        } else {
            block
        }
    }

    /// The refresh instructions a listed bank's venue needs in the slot the bank is read or moved.
    pub async fn cranks(&self, listed: &Listed) -> Vec<Instruction> {
        let user = &self.f.user;
        match listed {
            Listed::Venue(Venue::Kamino) => vec![
                user.make_kamino_refresh_reserve_ix(&self.f.kamino_bank)
                    .await,
                user.make_kamino_refresh_obligation_ix(&self.f.kamino_bank)
                    .await,
            ],
            Listed::Venue(Venue::Drift) => vec![
                user.make_drift_update_spot_market_cumulative_interest_ix(&self.f.drift_bank)
                    .await,
            ],
            Listed::Venue(Venue::Juplend) | Listed::Native(_) => vec![],
        }
    }

    pub async fn deposit_ix(&self, venue: Venue, amount: u64) -> Instruction {
        let (user, keeper) = (&self.f.user, self.f.keeper.pubkey());
        let (from, bank) = (self.keeper_token, self.venue_bank(venue));
        match venue {
            Venue::Kamino => {
                user.make_kamino_deposit_ix_with_authority(from, bank, amount, keeper)
                    .await
            }
            Venue::Drift => {
                user.make_drift_deposit_ix_with_authority(from, bank, amount, keeper, None)
                    .await
            }
            Venue::Juplend => {
                user.make_juplend_deposit_ix_with_authority(from, bank, amount, keeper)
                    .await
            }
        }
    }

    /// The keeper's withdraw from `venue`'s bank: `atoms` of the mint, or with `None` the
    /// account's whole balance. Kamino takes an amount in its own cTokens, so only the whole.
    pub async fn withdraw_ix(&self, venue: Venue, atoms: Option<u64>) -> Instruction {
        let (user, keeper) = (&self.f.user, self.f.keeper.pubkey());
        let (to, bank) = (self.keeper_token, self.venue_bank(venue));
        let (amount, all) = (atoms.unwrap_or(0), atoms.is_none().then_some(true));
        match venue {
            Venue::Kamino => {
                assert!(atoms.is_none(), "a partial Kamino withdraw is in cTokens");
                user.make_kamino_withdraw_ix_with_authority(to, bank, amount, all, keeper)
                    .await
            }
            Venue::Drift => {
                user.make_drift_withdraw_ix_with_authority(to, bank, amount, all, keeper, None)
                    .await
            }
            Venue::Juplend => {
                user.make_juplend_withdraw_ix_with_authority(to, bank, amount, all, keeper)
                    .await
            }
        }
    }

    fn start_ix(&self, venue: Venue, open: bool) -> Instruction {
        self.f.user.make_start_borrow_order_fill_ix(
            self.f.test_f.marginfi_group.key,
            self.order,
            self.bank.key,
            Some(self.venue_bank(venue).key),
            self.f.keeper.pubkey(),
            open,
            vec![],
        )
    }

    async fn end_ix(
        &self,
        venue: Venue,
        open: bool,
        priced: &[RebalanceBankMeta],
        opened: Vec<Pubkey>,
        closed: Vec<Pubkey>,
    ) -> Instruction {
        self.f
            .user
            .make_end_borrow_order_fill_ix(
                self.f.test_f.marginfi_group.key,
                self.order,
                self.bank.key,
                Some(self.venue_bank(venue).key),
                self.f.keeper.pubkey(),
                open,
                priced,
                opened,
                closed,
            )
            .await
    }

    /// The keeper's open into `venue`: borrow `borrowed` atoms, then the `deposit` leg. The fill
    /// prices its destination alone.
    pub async fn fill_ixs(
        &self,
        venue: Venue,
        borrowed: u64,
        deposit: Instruction,
    ) -> Vec<Instruction> {
        let destination = Listed::Venue(venue);
        // A supply rate with a deposit in is read from the venue's reward accounts.
        let rewards = self.order_state().await.has_spread();
        let mut ixs = vec![ComputeBudgetInstruction::set_compute_unit_limit(1_400_000)];
        ixs.extend(self.cranks(&destination).await);
        let priced = [self.block(&destination, rewards).await];
        ixs.push(self.start_ix(venue, true));
        let keeper = self.f.keeper.pubkey();
        let ui = borrowed as f64 / 1e6;
        ixs.push(
            self.f
                .user
                .make_borrow_ix_with_authority(self.keeper_token, &self.bank, ui, keeper)
                .await,
        );
        ixs.push(deposit);
        // The deposit leaves the venue's own state to refresh before `end` reads it.
        ixs.extend(self.cranks(&destination).await);
        let opened = vec![self.bank.key, self.venue_bank(venue).key];
        ixs.push(self.end_ix(venue, true, &priced, opened, vec![]).await);
        ixs
    }

    /// Borrow `borrowed` atoms and deposit `deposited` of them into `venue`'s bank.
    pub async fn fill(
        &self,
        venue: Venue,
        borrowed: u64,
        deposited: u64,
    ) -> Result<(), BanksClientError> {
        let deposit = self.deposit_ix(venue, deposited).await;
        let ixs = self.fill_ixs(venue, borrowed, deposit).await;
        self.process(&ixs).await
    }

    /// The keeper's close out of `venue`: withdraw `withdrawn` atoms, or with `None` the whole
    /// deposit, then repay `repaid` atoms, or with `all` the whole debt.
    pub async fn close(
        &self,
        venue: Venue,
        withdrawn: Option<u64>,
        repaid: u64,
        all: bool,
    ) -> Result<(), BanksClientError> {
        let keeper = self.f.keeper.pubkey();
        let listed = Listed::Venue(venue);
        let mut ixs = vec![ComputeBudgetInstruction::set_compute_unit_limit(1_400_000)];
        ixs.extend(self.cranks(&listed).await);
        ixs.push(self.start_ix(venue, false));
        ixs.push(self.withdraw_ix(venue, withdrawn).await);
        ixs.push(
            self.f
                .user
                .make_repay_ix_with_authority(
                    self.keeper_token,
                    &self.bank,
                    repaid as f64 / 1e6,
                    all.then_some(true),
                    keeper,
                )
                .await,
        );
        ixs.extend(self.cranks(&listed).await);
        // Emptied balances are gone by the time `end` reads the health set.
        let mut closed = Vec::new();
        if withdrawn.is_none() {
            closed.push(self.venue_bank(venue).key);
        }
        if all {
            closed.push(self.bank.key);
        }
        let priced = [self.block(&listed, false).await];
        ixs.push(self.end_ix(venue, false, &priced, vec![], closed).await);
        self.process(&ixs).await
    }

    /// Lift the borrow bank over the order's close level: a driver borrows 80% of it.
    pub async fn spike(&self) -> anyhow::Result<()> {
        let driver = self.f.test_f.create_marginfi_account().await;
        let posted = self.f.mint.create_token_account_and_mint_to(20_000.0).await;
        driver
            .try_bank_deposit(posted.key, &self.collateral, 20_000.0, None)
            .await?;
        let taken = self.f.mint.create_empty_token_account().await;
        driver
            .try_bank_borrow(taken.key, &self.bank, 8_000.0)
            .await?;
        Ok(())
    }

    /// Leave `venue`'s bank paying its depositors nothing, or with `well` several times what the
    /// idle borrow bank charges.
    pub async fn set_supply_rate(&self, venue: Venue, well: bool) -> anyhow::Result<()> {
        let f = &self.f;
        match (venue, well) {
            (Venue::Kamino, true) => {}
            (Venue::Kamino, false) => f.set_kamino_rate_zero().await,
            (Venue::Drift, true) => {
                f.seed_drift_liquidity(AMOUNT * 100).await?;
                f.set_drift_borrow_utilization(DRIFT_DST_BORROW_NUM, DRIFT_DST_BORROW_DEN)
                    .await;
            }
            (Venue::Drift, false) => f.set_drift_borrow_utilization(0, 1).await,
            (Venue::Juplend, true) => {
                f.stamp_juplend_reserve(1_000, 8_000, 1_000_000_000_000, 800_000_000_000)
                    .await
            }
            (Venue::Juplend, false) => f.stamp_juplend_reserve(0, 0, 1_000_000, 0).await,
        }
        Ok(())
    }

    /// The shares a deposit of each size, in atoms, books in `venue`'s bank: Kamino's cTokens at
    /// the reserve's rate, Drift's nine-decimal scaled balance, JupLend's fTokens one for one.
    pub async fn shares_model(&self, venue: Venue) -> impl Fn(u64) -> I80F48 {
        let reserve_key = self.f.kamino_bank.load().await.integration_acc_1;
        let reserve: MinimalReserve = self.f.test_f.load_and_deserialize(&reserve_key).await;
        move |amount| {
            let shares = match venue {
                Venue::Kamino => reserve.liquidity_to_collateral(amount).unwrap(),
                Venue::Drift => amount * 1_000,
                Venue::Juplend => amount,
            };
            I80F48::from_num(shares)
        }
    }

    pub async fn shares_for(&self, venue: Venue, amount: u64) -> I80F48 {
        self.shares_model(venue).await(amount)
    }

    /// The largest open into `venue`'s bank that leaves the account the health buffer.
    pub async fn most_by_health(&self, venue: Venue) -> u64 {
        let order = self.order_state().await;
        let destination = self.venue_bank(venue).key;
        let booked = self.shares_model(venue).await;
        let model = self.f.user.open_model(order.bank, Some(destination)).await;
        let unlent = available_liquidity(&self.bank.load().await);
        let top = unlent.unwrap().floor().to_num();
        largest_holding(top, |fill| model.room(fill, booked(fill)).is_some())
    }

    /// What `shares` of `venue`'s bank count as in atoms of the mint, and the rounding a leg may
    /// leave there, as the keeper's readers give them.
    pub async fn mint_units(&self, venue: Venue, shares: I80F48) -> (I80F48, I80F48) {
        let (fetched, clock) = self.fetched(&Listed::Venue(venue), false).await;
        (
            deposit_held(&fetched, shares, &clock).unwrap(),
            fill_dust(&fetched, &clock).unwrap(),
        )
    }

    pub async fn tag(&self, bank: Pubkey) -> (u16, u8) {
        let account = self.f.user.load().await;
        let balance = account.lending_account.get_balance(&bank).unwrap();
        (balance.tag, balance.tag_type)
    }

    pub async fn debt_shares(&self) -> I80F48 {
        let account = self.f.user.load().await;
        account.lending_account.liability_shares_in(&self.bank.key)
    }
}
