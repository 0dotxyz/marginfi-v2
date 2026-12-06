use crate::{
    check, check_eq,
    constants::PROGRAM_VERSION,
    errors::MarginfiError,
    math_error,
    prelude::MarginfiResult,
    state::{
        bank::BankImpl,
        marginfi_account::{
            calc_value, check_account_init_health_and_clear_tag, check_account_maint_health,
            get_health_components, run_cb_price_gate, LendingAccountImpl, MarginfiAccountImpl,
        },
        order::{snapshot_balances_outside, verify_balances_outside_unchanged},
        premium::{MarginfiAccountPremiumImpl, PremiumScratch},
        price::{OraclePriceFeedAdapter, PriceAdapter},
        rate::{
            deposit_capacity_of, maybe_realized_supply_apr, rate_of, underlying_of,
            venue_available_liquidity, venue_multiplier, yield_index_of,
        },
        rebalance::{accrue_native_bank, parse_rebalance_banks, ParsedBank},
    },
    utils::is_integration_asset_tag,
};
use anchor_lang::prelude::*;
use bytemuck::Zeroable;
use fixed::types::I80F48;
use marginfi_type_crate::{
    constants::{
        ASSET_TAG_DEFAULT, ASSET_TAG_DRIFT, ASSET_TAG_JUPLEND, ASSET_TAG_KAMINO, ASSET_TAG_SOL,
        ASSET_TAG_STAKED, BORROW_ORDER_DEFAULT_COOLDOWN_SECONDS, BORROW_ORDER_FILL_DUST_ATOMS,
        EMPTY_BALANCE_THRESHOLD, EXP_10_I80F48, INTEREST_DEFAULT_WINDOW_SECONDS,
        INTEREST_MAX_WINDOW_SECONDS, INTEREST_MIN_WINDOW_SECONDS, PREMIUM_ACTIVE,
    },
    types::{
        u32_to_milli, BalanceSide, Bank, BorrowOrder, BorrowOrderRecord, HealthCache,
        HealthPriceMode, MarginfiAccount, MarginfiGroup, OraclePriceType, PriceBias,
        RequirementType, ACCOUNT_IN_BORROW_ORDER, ACCOUNT_IN_BORROW_ORDER_INTERNAL,
        MAX_BORROW_ORDER_DESTINATIONS,
    },
};

/// The terms a placement or an update sets on an order. `None` leaves a field as it is, and a
/// zero level or spread sets none.
#[derive(Default)]
pub struct BorrowOrderTerms {
    pub amount: Option<u64>,
    pub open_below_apr: Option<u32>,
    pub close_above_apr: Option<u32>,
    pub cooldown_seconds: Option<u32>,
    pub window_seconds: Option<u32>,
    pub keeper_tip: Option<u64>,
    pub open_above_spread: Option<u32>,
    pub close_below_spread: Option<u32>,
    pub max_slippage: Option<u32>,
    pub fill_to_health: Option<bool>,
}

/// A bank an order may borrow from: native, the only kind with a borrow leg.
pub fn is_supported_borrow_bank(bank: &Bank) -> bool {
    matches!(bank.config.asset_tag, ASSET_TAG_DEFAULT | ASSET_TAG_SOL)
}

/// A bank an order may deposit into or withdraw from: native, or on a venue with both legs.
pub fn is_supported_asset_bank(bank: &Bank) -> bool {
    is_supported_borrow_bank(bank)
        || matches!(
            bank.config.asset_tag,
            ASSET_TAG_KAMINO | ASSET_TAG_DRIFT | ASSET_TAG_JUPLEND
        )
}

/// A bank whose deposit a close may sell: one an order may withdraw from, or a staked bank.
pub fn is_supported_collateral_bank(bank: &Bank) -> bool {
    is_supported_asset_bank(bank) || bank.config.asset_tag == ASSET_TAG_STAKED
}

/// Load `bank_ai` as a bank of `group` that passes `is_supported`.
fn load_supported_bank<'info>(
    group: &Pubkey,
    bank_ai: &'info AccountInfo<'info>,
    is_supported: fn(&Bank) -> bool,
) -> MarginfiResult<AccountLoader<'info, Bank>> {
    let loader = AccountLoader::<Bank>::try_from(bank_ai)
        .map_err(|_| error!(MarginfiError::InvalidBankAccount))?;
    {
        let bank = loader.load()?;
        check_eq!(bank.group, *group, MarginfiError::InvalidGroup);
        check!(
            is_supported(&bank),
            MarginfiError::BorrowOrderUnsupportedBank
        );
    }
    Ok(loader)
}

/// The key of `destination_ai`, once it is a bank `account` may list to deposit `mint` into: a
/// supported bank of `group` and of that mint, which the account does not owe.
pub fn validate_destination_bank<'info>(
    account: &MarginfiAccount,
    group: &Pubkey,
    mint: &Pubkey,
    destination_ai: &'info AccountInfo<'info>,
) -> MarginfiResult<Pubkey> {
    let destination = load_supported_bank(group, destination_ai, is_supported_asset_bank)?;
    check_eq!(
        destination.load()?.mint,
        *mint,
        MarginfiError::BorrowOrderInvalidConfig
    );
    // The deposit leg refuses a bank the account already borrows from.
    check!(
        account
            .lending_account
            .liability_shares_in(destination_ai.key)
            == I80F48::ZERO,
        MarginfiError::BorrowOrderInvalidConfig
    );
    Ok(*destination_ai.key)
}

/// The key of `collateral_ai`, once it is a bank whose deposit a close may sell: a supported bank
/// of `group` that `account` holds a deposit in.
pub fn validate_collateral_bank<'info>(
    account: &MarginfiAccount,
    group: &Pubkey,
    collateral_ai: &'info AccountInfo<'info>,
) -> MarginfiResult<Pubkey> {
    load_supported_bank(group, collateral_ai, is_supported_collateral_bank)?;
    check!(
        account.lending_account.asset_shares_in(collateral_ai.key) >= EMPTY_BALANCE_THRESHOLD,
        MarginfiError::BorrowOrderNoCollateral
    );
    Ok(*collateral_ai.key)
}

/// A share-derived delta must match its target within `dust`, the rounding of the legs.
pub fn check_within_dust(actual: I80F48, expected: I80F48, dust: I80F48) -> MarginfiResult {
    check!(
        actual
            .checked_sub(expected)
            .ok_or_else(math_error!())?
            .abs()
            <= dust,
        MarginfiError::BorrowOrderFillMismatch
    );
    Ok(())
}

/// How a destination bank's accounting units (cTokens, Drift scaled balance, fTokens) count in
/// native units of its mint. A native bank counts in the mint's own units.
pub struct DestinationUnits {
    /// The venue's exchange rate, or `None` for a native bank.
    multiplier: Option<I80F48>,
}

impl DestinationUnits {
    pub fn of<'info>(
        bank: &Bank,
        oracle_ais: &'info [AccountInfo<'info>],
        clock: &Clock,
    ) -> MarginfiResult<Self> {
        let multiplier = if is_integration_asset_tag(bank.config.asset_tag) {
            Some(venue_multiplier(bank, oracle_ais, clock)?)
        } else {
            None
        };
        Ok(Self { multiplier })
    }

    /// `amount` of the bank's accounting units, in native units of its mint.
    pub fn mint_units(&self, bank: &Bank, amount: I80F48) -> MarginfiResult<I80F48> {
        let Some(multiplier) = self.multiplier else {
            return Ok(amount);
        };
        Ok(underlying_of(amount, bank, multiplier)?
            .checked_mul(EXP_10_I80F48[bank.mint_decimals as usize])
            .ok_or_else(math_error!())?)
    }

    /// The rounding a leg may leave, in the mint's units: `BORROW_ORDER_FILL_DUST_ATOMS` of the
    /// venue's accounting tokens, and never under that many atoms.
    pub fn dust(&self) -> MarginfiResult<I80F48> {
        let per_token = self.multiplier.unwrap_or(I80F48::ONE).max(I80F48::ONE);
        Ok(I80F48::from_num(BORROW_ORDER_FILL_DUST_ATOMS)
            .checked_mul(per_token)
            .ok_or_else(math_error!())?)
    }

    /// The bank's supply index in the mint's units, whose growth is the yield it paid.
    pub fn yield_index(&self, bank: &Bank) -> MarginfiResult<I80F48> {
        yield_index_of(bank, self.multiplier.unwrap_or(I80F48::ONE))
    }

    /// Whether the bank has room for a deposit of `amount` tokens of its mint, under its own
    /// deposit limit and its venue's.
    pub fn has_room<'info>(
        &self,
        bank: &Bank,
        oracle_ais: &'info [AccountInfo<'info>],
        amount: u64,
        clock: &Clock,
    ) -> MarginfiResult<bool> {
        let Some(multiplier) = self.multiplier else {
            return Ok(bank.get_remaining_deposit_capacity()? >= amount);
        };
        let amount = calc_value(
            I80F48::from_num(amount),
            I80F48::ONE,
            bank.mint_decimals,
            None,
        )?;
        Ok(deposit_capacity_of(bank, multiplier, oracle_ais, clock)? >= amount)
    }

    /// What the bank could pay out before a withdrawal of `withdrawn` mint units ran: the liquidity
    /// it has now, its own or its venue's, plus what was withdrawn.
    pub fn payable<'info>(
        &self,
        bank: &Bank,
        oracle_ais: &'info [AccountInfo<'info>],
        token_reserve: Option<&AccountInfo>,
        withdrawn: I80F48,
        clock: &Clock,
    ) -> MarginfiResult<I80F48> {
        let liquid = match venue_available_liquidity(bank, oracle_ais, token_reserve, clock)? {
            Some(native) => I80F48::from_num(native),
            None => bank.get_available_liquidity()?,
        };
        Ok(liquid.checked_add(withdrawn).ok_or_else(math_error!())?)
    }
}

/// What a destination bank pays its depositors: the APR it realized over the order's window,
/// `None` while its rate readings do not reach back that far, and the rate it pays as it stands.
#[derive(Clone, Copy)]
pub struct SupplyAprs {
    pub realized: Option<I80F48>,
    pub spot: I80F48,
}

impl SupplyAprs {
    /// `destination`'s supply APRs over `window` seconds and as it stands, read through its
    /// priced `block`.
    pub fn of<'info>(
        destination: &Bank,
        block: &ParsedBank<'info>,
        units: &DestinationUnits,
        window: u32,
        clock: &Clock,
    ) -> MarginfiResult<Self> {
        let realized = maybe_realized_supply_apr(
            destination,
            window,
            units.yield_index(destination)?,
            clock.unix_timestamp,
        )?;
        let spot = rate_of(
            destination,
            block.oracles,
            block.token_reserve,
            block.rewards,
            clock,
        )?;
        Ok(Self { realized, spot })
    }
}

/// Whether the destination a close withdraws from has paid, and now pays, less than `order`'s
/// close spread over what the borrow costs. Its block, priced with its rewards, leads `remaining`.
pub fn close_spread_met<'info>(
    order: &BorrowOrder,
    remaining: &'info [AccountInfo<'info>],
    group_loader: &AccountLoader<'info, MarginfiGroup>,
    realized_apr: I80F48,
    spot_apr: I80F48,
    premium_apr: I80F48,
    clock: &Clock,
) -> MarginfiResult<bool> {
    if order.close_below_spread == 0 {
        return Ok(false);
    }
    let (priced, _) = parse_rebalance_banks(remaining, &group_loader.key(), 1, true, false)?;
    let block = priced_bank(&priced, &order.deposit_bank)?;
    accrue_native_bank(block, group_loader, clock)?;
    let destination = block.loader.load()?;
    let units = DestinationUnits::of(&destination, block.oracles, clock)?;
    let supply = SupplyAprs::of(&destination, block, &units, order.window_seconds, clock)?;
    Ok(supply.realized.is_some_and(|realized| {
        order.under_close_spread(realized, realized_apr, premium_apr)
            && order.under_close_spread(supply.spot, spot_apr, premium_apr)
    }))
}

/// The variable-borrow premium APR `account`'s debt in `bank` would pay after one more granule,
/// whose deposit grows `destination`'s share of the collateral mix `premium_scratch` holds.
#[allow(clippy::too_many_arguments)]
pub fn premium_apr_after_one_more(
    premium_scratch: &PremiumScratch,
    group: &MarginfiGroup,
    account: &MarginfiAccount,
    bank: &Bank,
    destination_key: &Pubkey,
    destination: &Bank,
    units: &DestinationUnits,
    granule: u64,
) -> MarginfiResult<I80F48> {
    if !bank.get_flag(PREMIUM_ACTIVE) {
        return Ok(I80F48::ZERO);
    }
    let index = account.lending_account.position_of(destination_key);
    let held = match index {
        Some(index) => units.mint_units(
            destination,
            destination
                .get_asset_amount(account.lending_account.balances[index].asset_shares.into())?,
        )?,
        None => I80F48::ZERO,
    };
    let growth = if held > I80F48::ZERO {
        I80F48::from_num(granule)
            .checked_div(held)
            .ok_or_else(math_error!())?
    } else {
        I80F48::ZERO
    };
    let rate =
        premium_scratch.rate_with_collateral_grown(group, bank.premium_tag, index, growth)?;
    Ok(u32_to_milli(rate))
}

/// Native tokens a further open could borrow before the health buffer on all the account owes
/// stops it, at the nearer of initial and maintenance health. `None` when the open breaks it.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn room_under_health_buffer<'info>(
    account: &mut MarginfiAccount,
    group: &MarginfiGroup,
    health_obs: &'info [AccountInfo<'info>],
    debt_bank: &Pubkey,
    asset_bank: &Pubkey,
    borrowed_shares: I80F48,
    deposited_shares: I80F48,
    opened: u64,
    initial: (I80F48, I80F48),
    price_mode: impl Fn() -> HealthPriceMode<'static>,
) -> MarginfiResult<Option<u64>> {
    let balances = &account.lending_account;
    let debt = balances
        .position_of(debt_bank)
        .ok_or_else(|| error!(MarginfiError::LendingAccountBalanceNotFound))?;
    let held_debt: I80F48 = balances.balances[debt].liability_shares.into();
    let deposit = balances
        .position_of(asset_bank)
        .map(|index| (index, I80F48::from(balances.balances[index].asset_shares)));
    let components = |account: &MarginfiAccount, requirement| {
        get_health_components(
            account,
            group,
            health_obs,
            requirement,
            &mut None,
            price_mode(),
            &mut None,
        )
    };
    let maintenance = components(account, RequirementType::Maintenance)?;

    // The open's worth is what one more open of the same size adds to each total.
    let balances = &mut account.lending_account.balances;
    balances[debt].liability_shares = held_debt
        .checked_add(borrowed_shares)
        .ok_or_else(math_error!())?
        .into();
    if let Some((index, held)) = deposit {
        balances[index].asset_shares = held
            .checked_add(deposited_shares)
            .ok_or_else(math_error!())?
            .into();
    }
    let initial_after_one_more = components(account, RequirementType::Initial)?;
    let maintenance_after_one_more = components(account, RequirementType::Maintenance)?;
    let balances = &mut account.lending_account.balances;
    balances[debt].liability_shares = held_debt.into();
    if let Some((index, held)) = deposit {
        balances[index].asset_shares = held.into();
    }

    let buffered = |value: I80F48| BorrowOrder::with_health_buffer(value).ok_or_else(math_error!());
    let room =
        |plain: (I80F48, I80F48), one_more: (I80F48, I80F48)| -> MarginfiResult<Option<u64>> {
            let health = plain
                .0
                .checked_sub(buffered(plain.1)?)
                .ok_or_else(math_error!())?;
            let deposit_worth = one_more.0.checked_sub(plain.0).ok_or_else(math_error!())?;
            let debt_worth = one_more.1.checked_sub(plain.1).ok_or_else(math_error!())?;
            let cost = buffered(debt_worth)?
                .checked_sub(deposit_worth)
                .ok_or_else(math_error!())?;
            Ok(BorrowOrder::room_by_health(opened, health, cost))
        };
    match (
        room(initial, initial_after_one_more)?,
        room(maintenance, maintenance_after_one_more)?,
    ) {
        (Some(by_initial), Some(by_maintenance)) => Ok(Some(by_initial.min(by_maintenance))),
        _ => Ok(None),
    }
}

/// The banks an `end` prices for `record`'s fill, parsed as rebalance blocks off the front of
/// `remaining`, and the health observation set after them.
pub fn parse_priced_banks<'info>(
    order: &BorrowOrder,
    record: &BorrowOrderRecord,
    remaining: &'info [AccountInfo<'info>],
    group: &Pubkey,
) -> MarginfiResult<(Vec<ParsedBank<'info>>, &'info [AccountInfo<'info>])> {
    let opens = record.kind == BorrowOrderRecord::RECORD_OPEN;
    let collateral_close = [order.collateral_bank, order.bank];
    let expected: &[Pubkey] = if order.to_bank() {
        core::slice::from_ref(&record.asset_bank)
    } else if !opens {
        &collateral_close
    } else {
        &[]
    };
    // A supply rate with a deposit in is read from the venue's reward and rate-model accounts.
    let prices_deposits = opens && order.has_spread();
    let (banks, health_obs) = parse_rebalance_banks(
        remaining,
        group,
        expected.len(),
        prices_deposits,
        prices_deposits,
    )?;
    check!(
        banks
            .iter()
            .zip(expected)
            .all(|(bank, key)| bank.key == *key),
        MarginfiError::BorrowOrderDestinationBankMissing
    );
    Ok((banks, health_obs))
}

/// The block among `priced` for the bank at `key`.
pub fn priced_bank<'a, 'info>(
    priced: &'a [ParsedBank<'info>],
    key: &Pubkey,
) -> MarginfiResult<&'a ParsedBank<'info>> {
    priced
        .iter()
        .find(|bank| bank.key == *key)
        .ok_or_else(|| error!(MarginfiError::BorrowOrderDestinationBankMissing))
}

/// `bank`'s real-time oracle price, taken at the `bias` end of its confidence band.
fn oracle_price<'info>(
    bank: &Bank,
    oracle_ais: &'info [AccountInfo<'info>],
    bias: PriceBias,
    clock: &Clock,
) -> MarginfiResult<I80F48> {
    OraclePriceFeedAdapter::try_from_bank(bank, oracle_ais, clock, false)?.get_price_of_type(
        OraclePriceType::RealTime,
        Some(bias),
        bank.config.oracle_max_confidence,
    )
}

/// What a close could have repaid from the deposit `destination` held, in the mint's units, and
/// the rounding its legs may leave. Refuses a withdrawal of more than `paid`.
pub fn reachable_from_deposit<'info>(
    destination: &Bank,
    block: &ParsedBank<'info>,
    pre_shares: I80F48,
    post_shares: I80F48,
    paid: I80F48,
    closable: I80F48,
    clock: &Clock,
) -> MarginfiResult<(I80F48, I80F48)> {
    let units = DestinationUnits::of(destination, block.oracles, clock)?;
    let dust = units.dust()?;
    let withdrawn_shares = pre_shares
        .checked_sub(post_shares)
        .ok_or_else(math_error!())?;
    let withdrawn =
        units.mint_units(destination, destination.get_asset_amount(withdrawn_shares)?)?;
    // The keeper may top a payment up from their own funds, never take more than they paid.
    check!(
        withdrawn <= paid + dust,
        MarginfiError::BorrowOrderFillMismatch
    );
    // What the destination held and could pay out before the withdraw, up to the debt.
    let held = units.mint_units(destination, destination.get_asset_amount(pre_shares)?)?;
    let payable = units.payable(
        destination,
        block.oracles,
        block.token_reserve,
        withdrawn,
        clock,
    )?;
    Ok((closable.min(held).min(payable), dust))
}

/// What a close could have repaid by selling the deposit `collateral` held, and the rounding its
/// legs may leave. Prices the collateral high and the debt low, and refuses a sale over `paid`.
#[allow(clippy::too_many_arguments)]
pub fn reachable_from_collateral<'info>(
    order: &BorrowOrder,
    bank: &Bank,
    bank_block: &ParsedBank<'info>,
    collateral: &Bank,
    collateral_block: &ParsedBank<'info>,
    pre_shares: I80F48,
    post_shares: I80F48,
    paid: I80F48,
    closable: I80F48,
    clock: &Clock,
) -> MarginfiResult<(I80F48, I80F48)> {
    let collateral_price =
        oracle_price(collateral, collateral_block.oracles, PriceBias::High, clock)?;
    let collateral_value = |shares: I80F48| {
        calc_value(
            collateral.get_asset_amount(shares)?,
            collateral_price,
            collateral.get_balance_decimals(),
            None,
        )
    };
    let debt_price = oracle_price(bank, bank_block.oracles, PriceBias::Low, clock)?;
    let debt_value =
        |amount: I80F48| calc_value(amount, debt_price, bank.get_balance_decimals(), None);

    let withdrawn_shares = pre_shares
        .checked_sub(post_shares)
        .ok_or_else(math_error!())?;
    let allowance = order
        .collateral_allowance(debt_value(paid)?)
        .ok_or_else(math_error!())?;
    check!(
        collateral_value(withdrawn_shares)? <= allowance,
        MarginfiError::BorrowOrderExcessCollateral
    );

    // The share of the deposit the collateral bank could pay out before the withdraw.
    let units = DestinationUnits::of(collateral, collateral_block.oracles, clock)?;
    let held = units.mint_units(collateral, collateral.get_asset_amount(pre_shares)?)?;
    let payable = units.payable(
        collateral,
        collateral_block.oracles,
        collateral_block.token_reserve,
        units.mint_units(collateral, collateral.get_asset_amount(withdrawn_shares)?)?,
        clock,
    )?;
    let mut sellable_value = collateral_value(pre_shares)?;
    if payable < held {
        let share = payable.checked_div(held).ok_or_else(math_error!())?;
        sellable_value = sellable_value
            .checked_mul(share)
            .ok_or_else(math_error!())?;
    }
    // The debt that value repays at the order's max slippage, up to what the order owes.
    let reachable = order
        .reachable_by_sale(closable, debt_value(closable)?, sellable_value)
        .ok_or_else(math_error!())?;
    Ok((reachable, I80F48::from_num(BORROW_ORDER_FILL_DUST_ATOMS)))
}

/// The passes a fill's legs skipped, once over `health_obs`: health at `requirement`, the breaker
/// gate, the premium refresh. Clears the in-fill flags and returns the collateral mix priced.
pub fn settle_fill<'info>(
    account: &mut MarginfiAccount,
    group: &MarginfiGroup,
    health_obs: &'info [AccountInfo<'info>],
    requirement: RequirementType,
    now: i64,
) -> MarginfiResult<PremiumScratch> {
    let mut premium_scratch = PremiumScratch::default();
    let health_cache = check_fill_health_and_refresh_premium(
        account,
        group,
        health_obs,
        requirement,
        now,
        &mut premium_scratch,
    )?;
    if account.lending_account.has_liabilities() {
        run_cb_price_gate(account, health_obs)?;
    }
    account.set_health_cache(health_cache);
    account.unset_flag(
        ACCOUNT_IN_BORROW_ORDER | ACCOUNT_IN_BORROW_ORDER_INTERNAL,
        false,
    );
    account.last_update = now as u64;
    Ok(premium_scratch)
}

/// Health at `requirement`, which clears the liquidation tag, plus the premium refresh; out of line
/// for the end instruction's stack.
#[inline(never)]
fn check_fill_health_and_refresh_premium<'info>(
    account: &mut MarginfiAccount,
    group: &MarginfiGroup,
    health_obs: &'info [AccountInfo<'info>],
    requirement: RequirementType,
    now: i64,
    premium_scratch: &mut PremiumScratch,
) -> MarginfiResult<HealthCache> {
    let mut health_cache = HealthCache::zeroed();
    health_cache.timestamp = now;
    match requirement {
        RequirementType::Initial => {
            check_account_init_health_and_clear_tag(
                account,
                group,
                health_obs,
                &mut Some(&mut health_cache),
                &mut Some(&mut *premium_scratch),
            )?;
            check!(
                !premium_scratch.refresh_unavailable(),
                MarginfiError::PremiumSnapshotUnavailable
            );
        }
        _ => {
            check_account_maint_health(
                account,
                group,
                health_obs,
                &mut Some(&mut health_cache),
                &mut Some(&mut *premium_scratch),
            )?;
            account.liquidation_tagged_at = 0;
        }
    }
    account.update_premium_snapshots(group, premium_scratch, now as u64, false)?;
    health_cache.program_version = PROGRAM_VERSION;
    health_cache.set_engine_ok(true);
    Ok(health_cache)
}

pub trait BorrowOrderImpl {
    /// Set a new order's terms. `destinations` are none for a wallet order, two or more for a
    /// reverse order, and one otherwise. A wallet order's close sells the `collateral` bank.
    #[allow(clippy::too_many_arguments)]
    fn initialize(
        &mut self,
        marginfi_account: Pubkey,
        authority: Pubkey,
        bank: Pubkey,
        terms: &BorrowOrderTerms,
        destinations: &[Pubkey],
        collateral: Option<Pubkey>,
        rebalance_order: Option<Pubkey>,
        bump: u8,
    ) -> MarginfiResult;

    /// Write the fields `terms` sets. A wallet order left with no close trigger drops its
    /// collateral bank, and an order that fills to the account's health keeps the amount it has.
    fn apply(&mut self, terms: &BorrowOrderTerms);

    /// Reject terms that cannot be acted on: no amount, no trigger, a window out of range, a close
    /// side that cannot repay or overlaps the open side, a list or flag its kind cannot use.
    fn validate(&self) -> MarginfiResult;

    /// Take over the borrow `account` has in `bank`, up to `amount`, as the order's fill. An order
    /// that deposits takes the first listed bank the account holds a deposit in to repay from.
    fn adopt_borrow(&mut self, account: &MarginfiAccount, bank: &Bank) -> MarginfiResult;

    /// Whether the order holds a borrow that `account` still owes.
    fn holds_borrow(&self, account: &MarginfiAccount) -> bool;

    /// Check that an open of `opened` stays within the health buffer and return the room it leaves,
    /// reading the initial health `settle_fill` has just stored on the account.
    #[allow(clippy::too_many_arguments)]
    fn check_fill_to_health<'info>(
        &self,
        account: &mut MarginfiAccount,
        group: &MarginfiGroup,
        health_obs: &'info [AccountInfo<'info>],
        asset_bank: &Pubkey,
        borrowed_shares: I80F48,
        deposited_shares: I80F48,
        opened: u64,
    ) -> MarginfiResult<u64>;

    /// A fill of `amount`, booked as `shares`, into `destination` (the default key for a wallet
    /// fill). An order that fills to the account's health takes what it then holds as its amount.
    fn record_fill(
        &mut self,
        amount: u64,
        shares: I80F48,
        destination: Pubkey,
        now: i64,
    ) -> MarginfiResult;

    /// A repayment of `shares` against an account that held `account_shares` before it. `filled`
    /// comes down by the same fraction, and a repayment of everything clears the deposit bank.
    fn record_repay(&mut self, shares: I80F48, account_shares: I80F48, now: i64) -> MarginfiResult;

    /// A rebalance moved the order's deposit whole into `destination`, a bank the order lists.
    fn follow_deposit(&mut self, destination: Pubkey) -> MarginfiResult;

    /// Clear the deposit bank once `account` holds under one share in it.
    fn forget_emptied_deposit_bank(&mut self, account: &MarginfiAccount);

    /// Replace the banks the order may deposit into. The bank holding its deposit stays listed.
    fn set_destinations(&mut self, destinations: &[Pubkey]) -> MarginfiResult;
}

impl BorrowOrderImpl for BorrowOrder {
    fn initialize(
        &mut self,
        marginfi_account: Pubkey,
        authority: Pubkey,
        bank: Pubkey,
        terms: &BorrowOrderTerms,
        destinations: &[Pubkey],
        collateral: Option<Pubkey>,
        rebalance_order: Option<Pubkey>,
        bump: u8,
    ) -> MarginfiResult {
        self.marginfi_account = marginfi_account;
        self.authority = authority;
        self.bank = bank;
        self.cooldown_seconds = BORROW_ORDER_DEFAULT_COOLDOWN_SECONDS;
        self.window_seconds = INTEREST_DEFAULT_WINDOW_SECONDS;
        if destinations.is_empty() {
            self.flags = BorrowOrder::DESTINATION_WALLET;
        }
        self.rebalance_order = rebalance_order.unwrap_or_default();
        self.bump = bump;
        self.set_destinations(destinations)?;
        self.apply(terms);
        self.collateral_bank = collateral.unwrap_or_default();
        self.validate()
    }

    fn apply(&mut self, terms: &BorrowOrderTerms) {
        let BorrowOrderTerms {
            amount,
            open_below_apr,
            close_above_apr,
            cooldown_seconds,
            window_seconds,
            keeper_tip,
            open_above_spread,
            close_below_spread,
            max_slippage,
            fill_to_health,
        } = *terms;
        match fill_to_health {
            Some(true) => self.flags |= BorrowOrder::FILL_TO_HEALTH,
            Some(false) => self.flags &= !BorrowOrder::FILL_TO_HEALTH,
            None => {}
        }
        if !self.fills_to_health() {
            self.amount = amount.unwrap_or(self.amount);
        }
        self.open_below_apr = open_below_apr.unwrap_or(self.open_below_apr);
        self.close_above_apr = close_above_apr.unwrap_or(self.close_above_apr);
        self.cooldown_seconds = cooldown_seconds.unwrap_or(self.cooldown_seconds);
        self.window_seconds = window_seconds.unwrap_or(self.window_seconds);
        self.keeper_tip = keeper_tip.unwrap_or(self.keeper_tip);
        self.open_above_spread = open_above_spread.unwrap_or(self.open_above_spread);
        self.close_below_spread = close_below_spread.unwrap_or(self.close_below_spread);
        self.max_slippage = max_slippage.unwrap_or(self.max_slippage);
        if self.to_wallet() && !self.has_close_side() {
            self.collateral_bank = Pubkey::default();
            self.max_slippage = 0;
        }
    }

    fn validate(&self) -> MarginfiResult {
        check!(
            self.fills_to_health() || self.amount > 0,
            MarginfiError::BorrowOrderInvalidConfig
        );
        check!(
            self.has_open_side() || self.has_close_side(),
            MarginfiError::BorrowOrderInvalidConfig
        );
        check!(
            !self.fills_to_health() || self.has_open_side(),
            MarginfiError::BorrowOrderInvalidConfig
        );
        check!(
            (INTEREST_MIN_WINDOW_SECONDS..=INTEREST_MAX_WINDOW_SECONDS)
                .contains(&self.window_seconds),
            MarginfiError::BorrowOrderInvalidConfig
        );
        check!(
            self.to_wallet() != self.to_bank(),
            MarginfiError::BorrowOrderInvalidConfig
        );
        // A close repays from the order's deposit, or by selling a wallet order's collateral.
        check!(
            self.sells_collateral() == (self.to_wallet() && self.has_close_side()),
            MarginfiError::BorrowOrderNoCloseSide
        );
        check!(
            self.collateral_bank != self.bank
                && (self.max_slippage == 0 || self.sells_collateral()),
            MarginfiError::BorrowOrderInvalidConfig
        );
        // A spread is read off the bank the funds are deposited into.
        check!(
            !self.has_spread() || self.to_bank(),
            MarginfiError::BorrowOrderInvalidConfig
        );
        // Each close trigger leaves a gap to the open trigger it mirrors.
        check!(
            self.close_above_apr == 0 || self.close_above_apr > self.open_below_apr,
            MarginfiError::BorrowOrderInvalidConfig
        );
        check!(
            self.open_above_spread == 0 || self.close_below_spread < self.open_above_spread,
            MarginfiError::BorrowOrderInvalidConfig
        );
        // Only a reverse order names more than one bank: at least two to move between.
        let destinations = self.destinations();
        check!(
            self.is_reverse() == (destinations.len() > 1),
            MarginfiError::BorrowOrderInvalidConfig
        );
        for (i, destination) in destinations.iter().enumerate() {
            check!(
                can_list(&self.bank, &destinations[..i], destination),
                MarginfiError::BorrowOrderInvalidConfig
            );
        }
        Ok(())
    }

    fn adopt_borrow(&mut self, account: &MarginfiAccount, bank: &Bank) -> MarginfiResult {
        let owed_shares = account.lending_account.liability_shares_in(&self.bank);
        check!(
            owed_shares >= EMPTY_BALANCE_THRESHOLD,
            MarginfiError::BorrowOrderNothingToClose
        );
        let owed = bank.get_liability_amount(owed_shares)?;
        let cap = I80F48::from_num(self.amount);
        // A takeover of all of the borrow holds the account's shares as they are, to the bit.
        let (taken, shares) = if cap >= owed {
            (owed, owed_shares)
        } else {
            (cap, bank.get_liability_shares(cap)?)
        };
        self.liability_shares = shares.into();
        self.amount = taken.round().to_num();
        self.filled = self.amount;
        if self.to_bank() {
            let held = self.destinations().iter().find(|bank| {
                account.lending_account.asset_shares_in(bank) >= EMPTY_BALANCE_THRESHOLD
            });
            self.deposit_bank =
                *held.ok_or_else(|| error!(MarginfiError::BorrowOrderNothingToClose))?;
        }
        self.validate()
    }

    fn holds_borrow(&self, account: &MarginfiAccount) -> bool {
        let owed_shares = account.lending_account.liability_shares_in(&self.bank);
        self.closable_shares(owed_shares) >= EMPTY_BALANCE_THRESHOLD
    }

    fn check_fill_to_health<'info>(
        &self,
        account: &mut MarginfiAccount,
        group: &MarginfiGroup,
        health_obs: &'info [AccountInfo<'info>],
        asset_bank: &Pubkey,
        borrowed_shares: I80F48,
        deposited_shares: I80F48,
        opened: u64,
    ) -> MarginfiResult<u64> {
        let stored = &account.health_cache;
        let initial = (stored.asset_value.into(), stored.liability_value.into());
        room_under_health_buffer(
            account,
            group,
            health_obs,
            &self.bank,
            asset_bank,
            borrowed_shares,
            deposited_shares,
            opened,
            initial,
            || HealthPriceMode::Live { liq_cache: None },
        )?
        .ok_or_else(|| error!(MarginfiError::BorrowOrderFillBreaksHealthBuffer))
    }

    fn record_fill(
        &mut self,
        amount: u64,
        shares: I80F48,
        destination: Pubkey,
        now: i64,
    ) -> MarginfiResult {
        check!(
            amount > 0 && (self.fills_to_health() || amount <= self.remaining()),
            MarginfiError::BorrowOrderExceedsRemaining
        );
        self.filled = self.filled.checked_add(amount).ok_or_else(math_error!())?;
        if self.fills_to_health() {
            self.amount = self.filled;
        }
        self.liability_shares = I80F48::from(self.liability_shares)
            .checked_add(shares)
            .ok_or_else(math_error!())?
            .into();
        self.deposit_bank = destination;
        self.last_exec_timestamp = now;
        Ok(())
    }

    fn record_repay(&mut self, shares: I80F48, account_shares: I80F48, now: i64) -> MarginfiResult {
        let tracked = I80F48::from(self.liability_shares);
        let held = tracked.min(account_shares);
        if shares >= held {
            self.filled = 0;
            self.liability_shares = I80F48::ZERO.into();
            self.deposit_bank = Pubkey::default();
        } else {
            let left = held.checked_sub(shares).ok_or_else(math_error!())?;
            // The share of the debt left, at most one, scales the principal.
            let principal = I80F48::from_num(self.filled)
                .checked_mul(left.checked_div(tracked).ok_or_else(math_error!())?)
                .ok_or_else(math_error!())?;
            self.filled = principal.round().to_num();
            self.liability_shares = left.into();
        }
        self.last_exec_timestamp = now;
        Ok(())
    }

    fn follow_deposit(&mut self, destination: Pubkey) -> MarginfiResult {
        check!(
            self.has_deposit_bank() && self.destinations().contains(&destination),
            MarginfiError::RebalanceNotReverseDeposit
        );
        self.deposit_bank = destination;
        Ok(())
    }

    fn forget_emptied_deposit_bank(&mut self, account: &MarginfiAccount) {
        let emptied = account
            .lending_account
            .get_balance(&self.deposit_bank)
            .is_none_or(|balance| balance.is_empty(BalanceSide::Assets));
        if emptied {
            self.deposit_bank = Pubkey::default();
        }
    }

    fn set_destinations(&mut self, destinations: &[Pubkey]) -> MarginfiResult {
        let count = destinations.len();
        check!(
            count <= MAX_BORROW_ORDER_DESTINATIONS
                && (!self.has_deposit_bank() || destinations.contains(&self.deposit_bank)),
            MarginfiError::BorrowOrderInvalidConfig
        );
        self.destination_banks = [Pubkey::default(); MAX_BORROW_ORDER_DESTINATIONS];
        self.destination_banks[..count].copy_from_slice(destinations);
        self.destination_bank_count = count as u8;
        Ok(())
    }
}

/// Whether an order borrowing from `bank` may list `destination` beside the banks in `listed`.
fn can_list(bank: &Pubkey, listed: &[Pubkey], destination: &Pubkey) -> bool {
    destination != bank && *destination != Pubkey::default() && !listed.contains(destination)
}

pub trait BorrowOrderRecordImpl {
    /// Snapshot every non-empty active balance outside `excluded` (the order's two banks), so `end`
    /// can prove the fill touched nothing else.
    fn snapshot_others(&mut self, account: &MarginfiAccount, excluded: &[Pubkey])
        -> MarginfiResult;

    /// Every snapshotted balance still holds its side, order tag and shares, and no other non-empty
    /// active balance exists outside `excluded`.
    fn verify_others_unchanged(
        &self,
        account: &MarginfiAccount,
        excluded: &[Pubkey],
    ) -> MarginfiResult;
}

impl BorrowOrderRecordImpl for BorrowOrderRecord {
    fn snapshot_others(
        &mut self,
        account: &MarginfiAccount,
        excluded: &[Pubkey],
    ) -> MarginfiResult {
        self.active_balance_count =
            snapshot_balances_outside(&mut self.balance_states, account, |balance| {
                excluded.contains(&balance.bank_pk)
            })?;
        Ok(())
    }

    fn verify_others_unchanged(
        &self,
        account: &MarginfiAccount,
        excluded: &[Pubkey],
    ) -> MarginfiResult {
        verify_balances_outside_unchanged(
            &self.balance_states[..self.active_balance_count as usize],
            account,
            |balance| excluded.contains(&balance.bank_pk),
            MarginfiError::BorrowOrderUntrackedBalance,
        )
    }
}

/// The order arithmetic a fill moves, and the rate read off the bank's ring.
#[cfg(test)]
mod tests {
    use super::*;
    use bytemuck::Zeroable;
    use marginfi_type_crate::constants::{
        ASSET_TAG_DEFAULT, ASSET_TAG_DRIFT, ASSET_TAG_KAMINO, ASSET_TAG_SOLEND,
        EMPTY_BALANCE_THRESHOLD,
    };
    use marginfi_type_crate::types::milli_to_u32;

    const WINDOW: u32 = INTEREST_MIN_WINDOW_SECONDS;
    const BANK: Pubkey = Pubkey::new_from_array([9; 32]);
    const DST: Pubkey = Pubkey::new_from_array([7; 32]);
    const COLLATERAL: Pubkey = Pubkey::new_from_array([6; 32]);
    const REBALANCE_ORDER: Pubkey = Pubkey::new_from_array([5; 32]);

    fn milli(bps: u32) -> u32 {
        milli_to_u32(I80F48::from_num(bps) / I80F48::from_num(10_000))
    }

    fn terms(amount: u64, open: u32, close: Option<u32>) -> BorrowOrderTerms {
        BorrowOrderTerms {
            amount: Some(amount),
            open_below_apr: Some(open),
            close_above_apr: close,
            cooldown_seconds: Some(0),
            ..Default::default()
        }
    }

    /// An order on `BANK` under `terms`.
    fn place_with(
        terms: &BorrowOrderTerms,
        destinations: &[Pubkey],
        collateral: Option<Pubkey>,
        rebalance_order: Option<Pubkey>,
    ) -> MarginfiResult<BorrowOrder> {
        let mut o = BorrowOrder::zeroed();
        o.initialize(
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            BANK,
            terms,
            destinations,
            collateral,
            rebalance_order,
            0,
        )
        .map(|_| o)
    }

    fn place(
        amount: u64,
        open: u32,
        close: Option<u32>,
        window: Option<u32>,
        destinations: &[Pubkey],
    ) -> MarginfiResult<BorrowOrder> {
        place_with(
            &BorrowOrderTerms {
                window_seconds: window,
                ..terms(amount, open, close)
            },
            destinations,
            None,
            (destinations.len() > 1).then_some(REBALANCE_ORDER),
        )
    }

    fn order(open_bps: u32) -> BorrowOrder {
        place(1_000, milli(open_bps), None, None, &[Pubkey::new_unique()]).unwrap()
    }

    #[test]
    fn a_repayment_reduces_the_principal_by_the_share_of_the_debt_it_retired() {
        let mut o = order(500);
        // Shares are booked at an index of 1.25, so 1,000 tokens are 800 shares.
        o.record_fill(1_000, I80F48::from_num(800), DST, 10)
            .unwrap();
        // 320 of 800 shares is 40% of the debt, interest included, so 40% of the principal.
        o.record_repay(I80F48::from_num(320), I80F48::from_num(800), 20)
            .unwrap();
        assert_eq!(o.filled, 600);
        assert_eq!(I80F48::from(o.liability_shares), I80F48::from_num(480));
        assert_eq!(o.last_exec_timestamp, 20);
        // A repayment of everything held clears both, however interest inflated it.
        o.record_repay(I80F48::from_num(481), I80F48::from_num(480), 30)
            .unwrap();
        assert_eq!(o.filled, 0);
        assert_eq!(I80F48::from(o.liability_shares), I80F48::ZERO);
        assert_eq!(o.remaining(), 1_000);
    }

    /// The user repaid 400 of the order's 1,000 shares by hand, so the order holds 600 at most.
    #[test]
    fn a_repayment_after_a_hand_repayment_counts_from_what_the_account_still_owes() {
        let mut o = order(500);
        o.record_fill(1_000, I80F48::from_num(1_000), DST, 10)
            .unwrap();
        // Half of the 600 the account still owes: the principal follows the same ratio.
        o.record_repay(I80F48::from_num(300), I80F48::from_num(600), 20)
            .unwrap();
        assert_eq!(o.filled, 300);
        assert_eq!(I80F48::from(o.liability_shares), I80F48::from_num(300));
        // The rest of it: the order is empty even though it never saw the hand repayment.
        o.record_repay(I80F48::from_num(300), I80F48::from_num(300), 30)
            .unwrap();
        assert_eq!(o.filled, 0);
        assert_eq!(I80F48::from(o.liability_shares), I80F48::ZERO);
    }

    /// `filled` times the shares left passes I80F48 from about 7.8e11 of each, which is 780 SOL.
    #[test]
    fn a_partial_repayment_of_a_large_order_keeps_its_books() {
        let large = |amount: u64| place(amount, milli(500), None, None, &[DST]).unwrap();
        // 1,000 SOL in lamports, 30% of it repaid.
        let mut o = large(1_000_000_000_000);
        o.record_fill(
            1_000_000_000_000,
            I80F48::from_num(1_000_000_000_000u64),
            DST,
            10,
        )
        .unwrap();
        o.record_repay(
            I80F48::from_num(300_000_000_000u64),
            I80F48::from_num(1_000_000_000_000u64),
            20,
        )
        .unwrap();
        assert_eq!(o.filled, 700_000_000_000);
        assert_eq!(
            I80F48::from(o.liability_shares),
            I80F48::from_num(700_000_000_000u64)
        );

        // The largest order there can be, half of it repaid.
        let mut o = large(u64::MAX);
        let all = I80F48::from_num(u64::MAX);
        o.record_fill(u64::MAX, all, DST, 10).unwrap();
        o.record_repay(all / 2, all, 20).unwrap();
        assert_eq!(o.filled, 1 << 63);
        assert_eq!(I80F48::from(o.liability_shares), all / 2);
    }

    #[test]
    fn fills_move_the_remainder_and_stay_bounded() {
        let mut o = order(500);
        assert_eq!(o.remaining(), 1_000);

        o.record_fill(400, I80F48::from_num(400), DST, 10).unwrap();
        assert_eq!(o.filled, 400);
        assert_eq!(o.remaining(), 600);
        assert_eq!(o.last_exec_timestamp, 10);

        assert!(o.record_fill(601, I80F48::ONE, DST, 20).is_err());
        assert!(o.record_fill(0, I80F48::ZERO, DST, 20).is_err());
        o.record_fill(600, I80F48::from_num(600), DST, 20).unwrap();
        assert_eq!(o.remaining(), 0);
        assert_eq!(I80F48::from(o.liability_shares), I80F48::from_num(1_000));
    }

    #[test]
    fn initialize_defaults_the_policy_and_rejects_it_out_of_range() {
        let to_bank = [DST];
        let o = place(1_000, milli(500), None, None, &to_bank).unwrap();
        assert_eq!(o.window_seconds, INTEREST_DEFAULT_WINDOW_SECONDS);
        assert_eq!(o.cooldown_seconds, 0);
        assert!(o.to_bank() && !o.to_wallet() && !o.has_deposit_bank());
        assert_eq!(o.destinations(), to_bank);

        assert!(place(0, milli(500), None, None, &to_bank).is_err());
        assert!(place(1_000, 0, None, None, &to_bank).is_err());
        assert!(place(1_000, milli(500), None, Some(WINDOW - 1), &to_bank).is_err());
        assert!(place(
            1_000,
            milli(500),
            None,
            Some(INTEREST_MAX_WINDOW_SECONDS + 1),
            &to_bank
        )
        .is_err());
        // A close level must sit above the open level and needs a destination to repay from.
        assert!(place(1_000, milli(500), Some(milli(500)), None, &to_bank).is_err());
        assert!(place(1_000, milli(500), Some(milli(1_500)), None, &to_bank).is_ok());
        assert!(place(1_000, milli(500), Some(milli(1_500)), None, &[]).is_err());
        let wallet = place(1_000, milli(500), None, None, &[]).unwrap();
        assert!(wallet.to_wallet() && !wallet.to_bank());
    }

    /// An order with the given amount, with `fill_to_health` set as asked.
    fn to_health(amount: u64, fill_to_health: Option<bool>) -> BorrowOrderTerms {
        BorrowOrderTerms {
            fill_to_health,
            ..terms(amount, milli(500), None)
        }
    }

    #[test]
    fn an_order_that_fills_to_health_needs_no_amount_and_ignores_one() {
        let fixed = place_with(&to_health(1_000, None), &[DST], None, None).unwrap();
        assert!(!fixed.fills_to_health());
        assert!(place_with(&to_health(0, None), &[DST], None, None).is_err());
        assert!(place_with(&to_health(0, Some(false)), &[DST], None, None).is_err());

        let mut o = place_with(&to_health(0, Some(true)), &[DST], None, None).unwrap();
        assert!(o.fills_to_health() && o.to_bank() && !o.to_wallet());
        assert_eq!((o.amount, o.remaining()), (0, 0));
        // The amount it is given is not kept, at placement or on an update.
        let given = place_with(&to_health(1_000, Some(true)), &[DST], None, None).unwrap();
        assert_eq!(given.amount, 0);
        o.apply(&to_health(5_000, None));
        assert_eq!(o.amount, 0);
        o.validate().unwrap();

        // Each fill sets the amount to what the order then holds, and a repayment leaves it, so
        // closes are measured against what the order held after its last fill.
        o.record_fill(400, I80F48::from_num(400), DST, 10).unwrap();
        o.record_repay(I80F48::from_num(100), I80F48::from_num(400), 20)
            .unwrap();
        assert_eq!((o.amount, o.filled, o.granule()), (400, 300, 4));
        o.record_fill(250, I80F48::from_num(250), DST, 30).unwrap();
        assert_eq!((o.amount, o.filled, o.remaining()), (550, 550, 0));

        // Turned off, the order keeps its amount, or takes the one given.
        let mut kept = o;
        kept.apply(&BorrowOrderTerms {
            fill_to_health: Some(false),
            ..Default::default()
        });
        assert!(!kept.fills_to_health());
        assert_eq!((kept.amount, kept.remaining()), (550, 0));
        o.apply(&to_health(900, Some(false)));
        assert!(!o.fills_to_health());
        assert_eq!((o.amount, o.remaining()), (900, 350));
        o.validate().unwrap();
        // Turned off holding nothing, it needs an amount.
        let mut empty = place_with(&to_health(0, Some(true)), &[DST], None, None).unwrap();
        empty.apply(&BorrowOrderTerms {
            fill_to_health: Some(false),
            ..Default::default()
        });
        assert!(empty.validate().is_err());
        // The wallet flag is untouched by either switch.
        let mut wallet = place_with(&to_health(0, Some(true)), &[], None, None).unwrap();
        assert!(wallet.to_wallet() && wallet.fills_to_health());
        wallet.apply(&to_health(700, Some(false)));
        assert!(wallet.to_wallet() && !wallet.fills_to_health());
    }

    #[test]
    fn an_order_with_no_open_side_cannot_fill_to_health() {
        let close_only = BorrowOrderTerms {
            fill_to_health: Some(true),
            ..terms(1_000, 0, Some(milli(1_200)))
        };
        assert!(place_with(&close_only, &[DST], None, None).is_err());
        // An update that drops the open side of an order that fills to health is refused too.
        let mut o = place_with(
            &BorrowOrderTerms {
                fill_to_health: Some(true),
                ..terms(0, milli(500), Some(milli(1_200)))
            },
            &[DST],
            None,
            None,
        )
        .unwrap();
        o.apply(&BorrowOrderTerms {
            open_below_apr: Some(0),
            ..Default::default()
        });
        assert!(o.validate().is_err());
    }

    #[test]
    fn the_destination_list_holds_distinct_banks_other_than_the_borrow_bank() {
        let keys: Vec<Pubkey> = (1..=MAX_BORROW_ORDER_DESTINATIONS as u8 + 1)
            .map(|n| Pubkey::new_from_array([n; 32]))
            .collect();
        let full = &keys[..MAX_BORROW_ORDER_DESTINATIONS];
        let o = place(1_000, milli(500), None, None, full).unwrap();
        assert_eq!(o.destinations(), full);
        // One more than the list holds, the same bank twice, and the default key.
        assert!(place(1_000, milli(500), None, None, &keys).is_err());
        assert!(place(1_000, milli(500), None, None, &[keys[0], keys[1], keys[0]]).is_err());
        assert!(place(1_000, milli(500), None, None, &[Pubkey::default()]).is_err());

        // Depositing into the borrow bank itself would net the position out.
        assert!(place(1_000, milli(500), None, None, &[keys[0], BANK]).is_err());
    }

    fn place_kind(
        destinations: &[Pubkey],
        rebalance_order: Option<Pubkey>,
    ) -> MarginfiResult<BorrowOrder> {
        place_with(
            &terms(1_000, milli(500), None),
            destinations,
            None,
            rebalance_order,
        )
    }

    /// An order with the given levels and spreads, over `destinations`.
    fn place_triggers(
        open_below: u32,
        close_above: Option<u32>,
        open_spread: Option<u32>,
        close_spread: Option<u32>,
        destinations: &[Pubkey],
    ) -> MarginfiResult<BorrowOrder> {
        place_with(
            &BorrowOrderTerms {
                open_above_spread: open_spread,
                close_below_spread: close_spread,
                ..terms(1_000, open_below, close_above)
            },
            destinations,
            None,
            None,
        )
    }

    fn venue_bank(asset_tag: u8) -> Bank {
        let mut bank = Bank::zeroed();
        bank.config.asset_tag = asset_tag;
        bank.mint_decimals = 6;
        bank
    }

    #[test]
    fn a_banks_asset_tag_decides_what_an_order_may_do_with_it() {
        // (asset tag, borrowed from, deposited into, sold from)
        let cases = [
            (ASSET_TAG_DEFAULT, true, true, true),
            (ASSET_TAG_SOL, true, true, true),
            (ASSET_TAG_STAKED, false, false, true),
            (ASSET_TAG_KAMINO, false, true, true),
            (ASSET_TAG_DRIFT, false, true, true),
            (ASSET_TAG_JUPLEND, false, true, true),
            (ASSET_TAG_SOLEND, false, false, false),
            (u8::MAX, false, false, false),
        ];
        for (asset_tag, borrowed_from, deposited_into, sold_from) in cases {
            let bank = venue_bank(asset_tag);
            assert_eq!(is_supported_borrow_bank(&bank), borrowed_from);
            assert_eq!(is_supported_asset_bank(&bank), deposited_into);
            assert_eq!(is_supported_collateral_bank(&bank), sold_from);
        }
    }

    #[test]
    fn a_venue_deposit_counts_in_the_mints_units_through_the_venues_rate() {
        let units = |multiplier: Option<f64>| DestinationUnits {
            multiplier: multiplier.map(I80F48::from_num),
        };
        let atoms = I80F48::from_num(100_000_000u64);

        // A native bank counts in the mint's own units, with the plain allowance.
        let native = venue_bank(ASSET_TAG_DEFAULT);
        assert_eq!(units(None).mint_units(&native, atoms).unwrap(), atoms);
        assert_eq!(units(None).dust().unwrap(), I80F48::from_num(2));

        // A cToken worth 1.25 of the mint: 100 of them count as 125, and may round by 2.5.
        let kamino = venue_bank(ASSET_TAG_KAMINO);
        let rate = units(Some(1.25));
        assert_eq!(
            rate.mint_units(&kamino, atoms).unwrap(),
            I80F48::from_num(125_000_000u64)
        );
        assert_eq!(rate.dust().unwrap(), I80F48::from_num(2.5));

        // Drift keeps nine decimals whatever the mint has, so 1,000 of its units are one atom.
        let drift = venue_bank(ASSET_TAG_DRIFT);
        let scaled = atoms * I80F48::from_num(1_000);
        assert_eq!(units(Some(1.0)).mint_units(&drift, scaled).unwrap(), atoms);
        // A unit worth under an atom leaves the allowance at its floor.
        assert_eq!(units(Some(0.5)).dust().unwrap(), I80F48::from_num(2));

        // An amount past what the fixed-point type holds errors.
        let huge = I80F48::MAX / I80F48::from_num(2);
        assert!(units(Some(4.0)).mint_units(&kamino, huge).is_err());
    }

    #[test]
    fn an_order_opens_on_a_level_or_a_spread_and_a_spread_needs_a_destination() {
        let one_bank = [DST];
        let (level, spread) = (milli(500), Some(milli(200)));
        // Either trigger opens an order, and one of them has to be set.
        assert!(place_triggers(level, None, None, None, &one_bank).is_ok());
        assert!(place_triggers(0, None, spread, None, &one_bank).is_ok());
        assert!(place_triggers(level, None, spread, None, &one_bank).is_ok());
        assert!(place_triggers(0, None, None, None, &one_bank).is_err());

        // A spread compares the borrow with a deposit, which a wallet order does not make.
        assert!(place_triggers(level, None, spread, None, &[]).is_err());
        assert!(place_triggers(level, None, None, Some(milli(50)), &[]).is_err());

        // The close spread sits under the open spread, as the close level sits over the open one.
        assert!(place_triggers(level, None, spread, Some(milli(199)), &one_bank).is_ok());
        assert!(place_triggers(level, None, spread, spread, &one_bank).is_err());
        assert!(place_triggers(level, None, spread, Some(milli(201)), &one_bank).is_err());
        // A close spread alone closes an order that opens on its level.
        let o = place_triggers(level, None, None, Some(milli(50)), &one_bank).unwrap();
        assert!(o.has_close_side());
        // An order with no open level takes any close level.
        assert!(place_triggers(0, Some(milli(1)), spread, None, &one_bank).is_ok());
    }

    #[test]
    fn only_a_reverse_order_names_more_than_one_bank() {
        let (first, second) = (DST, Pubkey::new_from_array([8; 32]));
        let single = place_kind(&[first], None).unwrap();
        assert!(single.to_bank() && !single.is_reverse() && !single.to_wallet());
        let reverse = place_kind(&[first, second], Some(REBALANCE_ORDER)).unwrap();
        assert!(reverse.to_bank() && reverse.is_reverse() && !reverse.to_wallet());
        assert_eq!(reverse.rebalance_order, REBALANCE_ORDER);

        assert!(place_kind(&[first, second], None).is_err());
        assert!(place_kind(&[first], Some(REBALANCE_ORDER)).is_err());
        assert!(place_kind(&[], Some(REBALANCE_ORDER)).is_err());
    }

    #[test]
    fn a_reverse_order_follows_its_deposit_only_into_a_bank_it_lists() {
        let keys: Vec<Pubkey> = (1..=3u8).map(|n| Pubkey::new_from_array([n; 32])).collect();
        let mut o = place_kind(&keys[..2], Some(REBALANCE_ORDER)).unwrap();
        // With no deposit held there is nothing to follow.
        assert!(o.follow_deposit(keys[1]).is_err());

        o.record_fill(400, I80F48::from_num(400), keys[0], 10)
            .unwrap();
        assert!(o.follow_deposit(keys[2]).is_err());
        assert_eq!(o.deposit_bank, keys[0]);
        o.follow_deposit(keys[1]).unwrap();
        assert_eq!(o.deposit_bank, keys[1]);
    }

    #[test]
    fn the_listed_banks_are_replaced_whole_around_the_deposit() {
        let keys: Vec<Pubkey> = (1..=9u8).map(|n| Pubkey::new_from_array([n; 32])).collect();
        let mut o = place_kind(&keys[..3], Some(REBALANCE_ORDER)).unwrap();
        o.record_fill(400, I80F48::from_num(400), keys[1], 10)
            .unwrap();

        // The bank holding the deposit stays listed. A refused list changes nothing.
        assert!(o.set_destinations(&[keys[0], keys[2]]).is_err());
        assert_eq!(o.destinations(), &keys[..3]);
        o.set_destinations(&[keys[1], keys[3]]).unwrap();
        assert_eq!(o.destinations(), [keys[1], keys[3]]);
        assert_eq!(o.destination_banks[2], Pubkey::default());
        o.validate().unwrap();

        // The list holds eight banks at most, and a reverse order keeps at least two.
        o.set_destinations(&keys[..MAX_BORROW_ORDER_DESTINATIONS])
            .unwrap();
        o.validate().unwrap();
        assert!(o.set_destinations(&keys).is_err());
        o.set_destinations(&keys[1..2]).unwrap();
        assert!(o.validate().is_err());
        // A bank is listed once, and is never the borrow bank.
        o.set_destinations(&[keys[1], keys[1]]).unwrap();
        assert!(o.validate().is_err());
        o.set_destinations(&[keys[1], BANK]).unwrap();
        assert!(o.validate().is_err());

        // An order with one bank swaps it while it holds no deposit, and names one bank only.
        let mut single = place_kind(&keys[..1], None).unwrap();
        single.set_destinations(&keys[1..2]).unwrap();
        single.validate().unwrap();
        assert_eq!(single.destinations(), [keys[1]]);
        single.set_destinations(&keys[..2]).unwrap();
        assert!(single.validate().is_err());
        single.set_destinations(&keys[1..2]).unwrap();
        single
            .record_fill(400, I80F48::from_num(400), keys[1], 10)
            .unwrap();
        assert!(single.set_destinations(&keys[..1]).is_err());
    }

    #[test]
    fn an_order_needs_one_trigger_and_either_side_alone_is_enough() {
        let one_bank = [DST];
        let (open, close) = (milli(500), Some(milli(1_200)));
        let open_only = place(1_000, open, None, None, &one_bank).unwrap();
        assert!(open_only.has_open_side() && !open_only.has_close_side());
        let close_only = place(1_000, 0, close, None, &one_bank).unwrap();
        assert!(!close_only.has_open_side() && close_only.has_close_side());
        let both = place(1_000, open, close, None, &one_bank).unwrap();
        assert!(both.has_open_side() && both.has_close_side());
        assert!(place(1_000, 0, None, None, &one_bank).is_err());

        // A close spread alone is a close side, and an open spread alone an open side.
        let on_spreads = |open_spread, close_spread| {
            place_triggers(0, None, open_spread, close_spread, &one_bank).unwrap()
        };
        let o = on_spreads(None, Some(milli(50)));
        assert!(!o.has_open_side() && o.has_close_side());
        let o = on_spreads(Some(milli(200)), None);
        assert!(o.has_open_side() && !o.has_close_side());
    }

    fn wallet(close: Option<u32>, collateral: Option<Pubkey>) -> MarginfiResult<BorrowOrder> {
        place_with(
            &BorrowOrderTerms {
                max_slippage: collateral.map(|_| u32::MAX / 100),
                ..terms(1_000, milli(500), close)
            },
            &[],
            collateral,
            None,
        )
    }

    #[test]
    fn a_wallet_order_closes_only_by_selling_a_collateral_bank() {
        let close = Some(milli(1_200));
        let o = wallet(close, Some(COLLATERAL)).unwrap();
        assert!(o.to_wallet() && o.sells_collateral());
        assert_eq!(o.close_source(), COLLATERAL);
        assert_eq!(o.tagged_banks(), [BANK, COLLATERAL]);
        assert_eq!(o.max_slippage, u32::MAX / 100);

        // A close trigger needs the bank to sell, and that bank needs a close trigger.
        assert!(wallet(close, None).is_err());
        assert!(wallet(None, Some(COLLATERAL)).is_err());
        assert!(wallet(close, Some(BANK)).is_err());
        // An order that deposits repays from its deposit, and has no slippage to bound.
        let depositing = terms(1_000, milli(500), close);
        assert!(place_with(&depositing, &[DST], Some(COLLATERAL), None).is_err());
        let slipping = BorrowOrderTerms {
            max_slippage: Some(1),
            ..terms(1_000, milli(500), close)
        };
        assert!(place_with(&slipping, &[DST], None, None).is_err());
        let o = place_with(&depositing, &[DST], None, None).unwrap();
        assert!(!o.sells_collateral());
        assert_eq!(o.close_source(), Pubkey::default());
        assert_eq!(o.tagged_banks(), [BANK, DST]);

        // A reverse order's deposit is untagged, and so is a wallet order with nothing to sell.
        let reverse = place_kind(&[DST, COLLATERAL], Some(REBALANCE_ORDER)).unwrap();
        assert_eq!(reverse.tagged_banks(), [BANK, Pubkey::default()]);
        let open_only = wallet(None, None).unwrap();
        assert_eq!(open_only.tagged_banks(), [BANK, Pubkey::default()]);
    }

    #[test]
    fn an_update_that_drops_the_close_trigger_drops_the_collateral_bank() {
        let mut o = wallet(Some(milli(1_200)), Some(COLLATERAL)).unwrap();
        o.apply(&BorrowOrderTerms {
            close_above_apr: Some(0),
            ..Default::default()
        });
        assert!(!o.sells_collateral());
        assert_eq!(o.max_slippage, 0);
        o.validate().unwrap();

        // The other fields an update leaves out stay as they were.
        assert_eq!(o.open_below_apr, milli(500));
        assert_eq!(o.amount, 1_000);
    }

    /// A bank whose debt index is 1.25, so 800 shares are 1,000 tokens.
    fn indexed_bank() -> Bank {
        let mut bank = Bank::zeroed();
        bank.liability_share_value = I80F48::from_num(1.25).into();
        bank
    }

    /// At an index that does not divide evenly, shares turned into tokens and back come out one
    /// bit short. An order that takes over all of the borrow holds the account's shares exactly.
    #[test]
    fn a_takeover_of_the_whole_borrow_holds_the_accounts_shares_to_the_bit() {
        let mut bank = Bank::zeroed();
        bank.liability_share_value = (I80F48::ONE + I80F48::from_num(1) / 3).into();
        let shares = I80F48::from_num(1_000_000) + I80F48::DELTA;
        let owed = bank.get_liability_amount(shares).unwrap();
        assert!(bank.get_liability_shares(owed).unwrap() < shares);

        let mut o = wallet_close_only(u64::MAX).unwrap();
        o.adopt_borrow(&account_with(shares, &[COLLATERAL], I80F48::ONE), &bank)
            .unwrap();
        assert_eq!(I80F48::from(o.liability_shares), shares);
        assert_eq!(o.filled, owed.round().to_num::<u64>());
        // A cap that binds takes the shares of exactly that many tokens.
        let mut o = wallet_close_only(900_000).unwrap();
        o.adopt_borrow(&account_with(shares, &[COLLATERAL], I80F48::ONE), &bank)
            .unwrap();
        assert_eq!(
            I80F48::from(o.liability_shares),
            bank.get_liability_shares(I80F48::from_num(900_000))
                .unwrap()
        );
        assert_eq!(o.filled, 900_000);
    }

    /// An account that owes `owed` shares in `BANK` and holds `held` shares in each of `banks`.
    fn account_with(owed: I80F48, banks: &[Pubkey], held: I80F48) -> MarginfiAccount {
        let mut account = MarginfiAccount::zeroed();
        let balances = &mut account.lending_account.balances;
        balances[0].active = 1;
        balances[0].bank_pk = BANK;
        balances[0].liability_shares = owed.into();
        for (balance, bank) in balances[1..].iter_mut().zip(banks) {
            balance.active = 1;
            balance.bank_pk = *bank;
            balance.asset_shares = held.into();
        }
        account
    }

    #[test]
    fn an_order_with_no_open_trigger_takes_over_the_borrow_the_account_owes() {
        let close_only = |amount: u64| wallet_close_only(amount).unwrap();
        let (bank, shares) = (indexed_bank(), I80F48::from_num(800));
        let owing = account_with(shares, &[COLLATERAL], I80F48::ONE);

        // All of it: the order's amount is what it took over.
        let mut o = close_only(u64::MAX);
        o.adopt_borrow(&owing, &bank).unwrap();
        assert_eq!((o.amount, o.filled), (1_000, 1_000));
        assert_eq!(I80F48::from(o.liability_shares), shares);
        assert_eq!(o.remaining(), 0);
        assert_eq!(o.last_exec_timestamp, 0);

        // No more than the amount asked for: 400 tokens are 320 shares.
        let mut o = close_only(400);
        o.adopt_borrow(&owing, &bank).unwrap();
        assert_eq!((o.amount, o.filled), (400, 400));
        assert_eq!(I80F48::from(o.liability_shares), I80F48::from_num(320));

        // Under one share is no borrow.
        let dust = EMPTY_BALANCE_THRESHOLD - I80F48::DELTA;
        let mut o = close_only(u64::MAX);
        assert!(o
            .adopt_borrow(&account_with(dust, &[COLLATERAL], I80F48::ONE), &bank)
            .is_err());
        let mut o = close_only(u64::MAX);
        o.adopt_borrow(
            &account_with(EMPTY_BALANCE_THRESHOLD, &[COLLATERAL], I80F48::ONE),
            &bank,
        )
        .unwrap();
        assert_eq!(o.filled, 1);
    }

    fn wallet_close_only(amount: u64) -> MarginfiResult<BorrowOrder> {
        place_with(
            &BorrowOrderTerms {
                max_slippage: Some(u32::MAX / 100),
                ..terms(amount, 0, Some(milli(1_200)))
            },
            &[],
            Some(COLLATERAL),
            None,
        )
    }

    #[test]
    fn an_order_that_takes_over_a_borrow_takes_the_listed_bank_holding_a_deposit() {
        let (bank, shares) = (indexed_bank(), I80F48::from_num(800));
        let other = Pubkey::new_from_array([8; 32]);
        let close_only = |destinations: &[Pubkey]| {
            place(u64::MAX, 0, Some(milli(1_200)), None, destinations).unwrap()
        };

        let mut single = close_only(&[DST]);
        single
            .adopt_borrow(&account_with(shares, &[DST], I80F48::ONE), &bank)
            .unwrap();
        assert_eq!(single.deposit_bank, DST);
        assert_eq!(single.close_source(), DST);
        // Under one share in the listed bank is no deposit to repay from.
        let dust = EMPTY_BALANCE_THRESHOLD - I80F48::DELTA;
        assert!(close_only(&[DST])
            .adopt_borrow(&account_with(shares, &[DST], dust), &bank)
            .is_err());
        assert!(close_only(&[DST])
            .adopt_borrow(&account_with(shares, &[other], I80F48::ONE), &bank)
            .is_err());

        // A reverse order takes the first bank it lists that holds one.
        let mut reverse = close_only(&[DST, other]);
        reverse
            .adopt_borrow(&account_with(shares, &[other], I80F48::ONE), &bank)
            .unwrap();
        assert_eq!(reverse.deposit_bank, other);
        let mut reverse = close_only(&[DST, other]);
        reverse
            .adopt_borrow(&account_with(shares, &[other, DST], I80F48::ONE), &bank)
            .unwrap();
        assert_eq!(reverse.deposit_bank, DST);
    }

    #[test]
    fn an_order_holds_a_borrow_from_one_share_the_account_still_owes() {
        let mut o = order(500);
        let owing = |shares: I80F48| account_with(shares, &[], I80F48::ZERO);
        // Nothing borrowed yet, whatever the account owes by hand.
        assert!(!o.holds_borrow(&owing(I80F48::from_num(500))));

        o.record_fill(1_000, I80F48::from_num(800), DST, 10)
            .unwrap();
        assert!(o.holds_borrow(&owing(I80F48::from_num(800))));
        assert!(o.holds_borrow(&owing(EMPTY_BALANCE_THRESHOLD)));
        // The user repaid it by hand down to dust: the order holds nothing a close could repay.
        assert!(!o.holds_borrow(&owing(EMPTY_BALANCE_THRESHOLD - I80F48::DELTA)));
        assert!(!o.holds_borrow(&MarginfiAccount::zeroed()));
    }

    /// The deposit left its bank by hand or in a liquidation. Under one share is nothing.
    #[test]
    fn an_order_forgets_a_destination_the_account_holds_nothing_in() {
        let other = Pubkey::new_from_array([8; 32]);
        let filled = || {
            let mut o = place(1_000, milli(500), None, None, &[DST, other]).unwrap();
            o.record_fill(400, I80F48::from_num(400), DST, 10).unwrap();
            o
        };
        let holding = |bank: Pubkey, shares: I80F48| {
            let mut account = MarginfiAccount::zeroed();
            let balance = &mut account.lending_account.balances[0];
            balance.active = 1;
            balance.bank_pk = bank;
            balance.asset_shares = shares.into();
            account
        };

        let mut o = filled();
        o.forget_emptied_deposit_bank(&holding(DST, EMPTY_BALANCE_THRESHOLD));
        assert_eq!(o.deposit_bank, DST);
        o.forget_emptied_deposit_bank(&holding(DST, EMPTY_BALANCE_THRESHOLD - I80F48::DELTA));
        assert_eq!(o.deposit_bank, Pubkey::default());
        assert!(o.may_deposit_into(&DST) && !o.may_deposit_into(&other));

        // A balance in another listed bank is not the order's deposit.
        let mut o = filled();
        o.forget_emptied_deposit_bank(&holding(other, I80F48::from_num(400)));
        assert_eq!(o.deposit_bank, Pubkey::default());
        // The books of the fills are untouched.
        assert_eq!(o.filled, 400);
        assert_eq!(I80F48::from(o.liability_shares), I80F48::from_num(400));
    }

    #[test]
    fn a_fill_joins_the_deposit_and_a_close_of_everything_frees_the_first_listed_bank() {
        let other = Pubkey::new_from_array([8; 32]);
        let mut o = place(1_000, milli(500), None, None, &[DST, other]).unwrap();
        assert!(o.may_deposit_into(&DST) && !o.may_deposit_into(&other));
        o.record_fill(400, I80F48::from_num(400), DST, 10).unwrap();
        // A rebalance moves the deposit, and a fill joins it where it sits.
        o.follow_deposit(other).unwrap();
        assert_eq!(o.deposit_bank, other);
        assert!(o.may_deposit_into(&other) && !o.may_deposit_into(&DST));

        // A partial repayment leaves the deposit bank in place.
        o.record_repay(I80F48::from_num(100), I80F48::from_num(400), 20)
            .unwrap();
        assert_eq!(o.deposit_bank, other);
        o.record_repay(I80F48::from_num(300), I80F48::from_num(300), 30)
            .unwrap();
        assert_eq!(o.deposit_bank, Pubkey::default());
        assert!(o.may_deposit_into(&DST) && !o.may_deposit_into(&other));
    }
}
