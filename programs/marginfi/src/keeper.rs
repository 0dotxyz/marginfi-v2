//! Readers a keeper runs off chain to feed `marginfi_type_crate::keeper` the numbers that come from
//! the rate curve, the risk engine, the oracles and the venues. Not compiled into the program.

use crate::{
    check, math_error,
    prelude::*,
    state::{
        bank::BankImpl,
        borrow_order::{oracle_price, room_under_health_buffer, DestinationUnits},
        marginfi_account::{
            calc_value, get_health_components, get_tagged_account_health_components,
            LendingAccountImpl,
        },
        order::OrderRates,
        premium::{BalancePremiumImpl, PremiumScratch},
        price::{load_drift_spot_market, load_kamino_reserve},
        rate::{
            self, borrow_rate_at, check_drift_market_fresh, deposit_capacity_of,
            load_juplend_reserve, rate_at, venue_ai, NativeRateModel,
        },
        rebalance::{parse_rebalance_banks, ParsedBank},
    },
    utils::{is_integration_asset_tag, NumTraitsWithTolerance},
};
use anchor_lang::prelude::*;
use fixed::types::I80F48;
use marginfi_type_crate::{
    constants::{
        ASSET_TAG_DRIFT, ASSET_TAG_JUPLEND, ASSET_TAG_KAMINO, EXP_10_I80F48, PREMIUM_ACTIVE,
        ZERO_AMOUNT_THRESHOLD,
    },
    keeper::bank::available_liquidity,
    types::{
        u32_to_milli, BalanceSide, Bank, BorrowOrder, BorrowOrderRates, HealthPriceMode,
        MarginfiAccount, MarginfiGroup, Order, PriceBias, RequirementType, PREMIUM_TAG_EMPTY,
    },
};

/// An account as fetched from the chain.
#[derive(Clone, Debug)]
pub struct FetchedAccount {
    pub key: Pubkey,
    pub owner: Pubkey,
    pub lamports: u64,
    pub data: Vec<u8>,
}

/// A bank and the accounts that price it, as fetched from the chain. A venue reader refuses a
/// venue account that is stale at the clock it is given, as the program does.
#[derive(Clone, Debug)]
pub struct FetchedBank {
    pub bank: FetchedAccount,
    /// JupLend's `TokenReserve` of the bank's mint.
    pub token_reserve: Option<FetchedAccount>,
    /// The accounts only a venue's supply rate is read with: Kamino's lending market, or
    /// JupLend's rewards model, fToken mint and rate model.
    pub rewards: Vec<FetchedAccount>,
    /// The bank's oracle accounts, in the order its config lists them.
    pub oracles: Vec<FetchedAccount>,
}

fn account_infos(fetched: &mut [FetchedAccount]) -> Vec<AccountInfo<'_>> {
    fetched
        .iter_mut()
        .map(|fetched| {
            AccountInfo::new(
                &fetched.key,
                false,
                false,
                &mut fetched.lamports,
                &mut fetched.data,
                &fetched.owner,
                false,
            )
        })
        .collect()
}

/// The bank `fetched` holds. Refused for an account that is not a bank.
pub fn bank_state(fetched: &FetchedAccount) -> MarginfiResult<Bank> {
    let bytes = fetched
        .data
        .get(..8 + std::mem::size_of::<Bank>())
        .ok_or(MarginfiError::InvalidBankAccount)?;
    check!(
        bytes[..8] == Bank::DISCRIMINATOR,
        MarginfiError::InvalidBankAccount
    );
    Ok(bytemuck::pod_read_unaligned(&bytes[8..]))
}

/// Accrues `bank`, a native bank, to `clock`. A bank on a venue, or one accrued at or after
/// `clock`, is left as it is.
fn accrue_to(
    bank: &mut Bank,
    group: &MarginfiGroup,
    clock: &Clock,
    #[cfg(not(feature = "client"))] key: Pubkey,
) -> MarginfiResult {
    if is_integration_asset_tag(bank.config.asset_tag) || clock.unix_timestamp <= bank.last_update {
        return Ok(());
    }
    bank.accrue_interest(
        clock.unix_timestamp,
        group,
        #[cfg(not(feature = "client"))]
        key,
    )
}

/// `fetched`, a bank account, as a transaction at `clock` reads the bank once it has accrued it:
/// a native bank's interest accrued to `clock`, and any other bank as it is.
pub fn accrued(
    fetched: &FetchedAccount,
    group: &MarginfiGroup,
    clock: &Clock,
) -> MarginfiResult<FetchedAccount> {
    let mut bank = bank_state(fetched)?;
    accrue_to(
        &mut bank,
        group,
        clock,
        #[cfg(not(feature = "client"))]
        fetched.key,
    )?;
    let mut accrued = fetched.clone();
    accrued.data[8..8 + std::mem::size_of::<Bank>()].copy_from_slice(bytemuck::bytes_of(&bank));
    Ok(accrued)
}

/// `fetched` with its bank accrued to `clock`.
fn accrued_block(
    fetched: &FetchedBank,
    group: &MarginfiGroup,
    clock: &Clock,
) -> MarginfiResult<FetchedBank> {
    Ok(FetchedBank {
        bank: accrued(&fetched.bank, group, clock)?,
        ..fetched.clone()
    })
}

/// Runs `read` over `fetched`'s bank and its accounts, parsed as the program parses a bank's
/// block in an order's or a rebalance's accounts.
fn read_bank<T>(
    fetched: &FetchedBank,
    read: impl for<'info> FnOnce(&Bank, &ParsedBank<'info>) -> MarginfiResult<T>,
) -> MarginfiResult<T> {
    bank_state(&fetched.bank)?;
    let mut block = vec![fetched.bank.clone()];
    block.extend(fetched.token_reserve.clone());
    block.extend(fetched.rewards.iter().cloned());
    block.extend(fetched.oracles.iter().cloned());
    let ais = account_infos(&mut block);
    let group = AccountLoader::<Bank>::try_from(&ais[0])
        .map_err(|_| error!(MarginfiError::InvalidBankAccount))?
        .load()?
        .group;
    let with_rewards = !fetched.rewards.is_empty();
    let (parsed, _) = parse_rebalance_banks(&ais, &group, 1, with_rewards, true)?;
    let block = &parsed[0];
    let bank = block.loader.load()?;
    read(&bank, block)
}

/// The supply APR `bank` pays once `extra_native` more native tokens of its mint are deposited:
/// off its own curve for a native bank, off its venue's state for a bank on a venue.
pub fn supply_rate_at(
    bank: &FetchedBank,
    extra_native: u64,
    clock: &Clock,
) -> MarginfiResult<I80F48> {
    read_bank(bank, |state, block| {
        rate_at(
            state,
            block.oracles,
            block.token_reserve,
            block.rewards,
            extra_native,
            clock,
        )
    })
}

/// The borrow and supply APRs of `bank`, a native bank, once its legs book a deposit of
/// `deposited` and a borrow of `borrowed` native tokens.
pub fn native_rates_at(
    bank: &Bank,
    group: &MarginfiGroup,
    deposited: u64,
    borrowed: u64,
) -> MarginfiResult<(I80F48, I80F48)> {
    check!(
        !is_integration_asset_tag(bank.config.asset_tag),
        MarginfiError::WrongAssetTagForStandardInstructions
    );
    let mut moved = *bank;
    moved.change_asset_shares(bank.get_asset_shares(I80F48::from_num(deposited))?, true)?;
    moved.change_liability_shares(bank.get_liability_shares(I80F48::from_num(borrowed))?, true)?;
    Ok((
        borrow_rate_at(&moved, group, 0)?,
        NativeRateModel::new(&moved)?.rate_at(0)?,
    ))
}

/// The rates an open of `size` native tokens leaves: `bank`'s borrow rate with it borrowed and,
/// for an order with a spread, `destination`'s supply rate with it deposited.
pub fn open_rates_at(
    order: &BorrowOrder,
    bank: &Bank,
    group: &MarginfiGroup,
    destination: Option<&FetchedBank>,
    clock: &Clock,
    size: u64,
) -> MarginfiResult<BorrowOrderRates> {
    let supply_apr = match destination {
        Some(destination) if order.has_spread() => {
            let destination = accrued_block(destination, group, clock)?;
            Some(supply_rate_at(&destination, size, clock)?)
        }
        _ => None,
    };
    let mut bank = *bank;
    accrue_to(
        &mut bank,
        group,
        clock,
        #[cfg(not(feature = "client"))]
        order.bank,
    )?;
    Ok(BorrowOrderRates {
        borrow_apr: borrow_rate_at(&bank, group, size)?,
        supply_apr,
    })
}

/// What `StartExecuteOrder` reads for `order`'s interest trigger: the pair's rates and the
/// equity-weighted value of its two balances. `asset_bank` carries its rewards accounts.
pub fn order_rates(
    order: &Order,
    account: &MarginfiAccount,
    group: &MarginfiGroup,
    asset_bank: &FetchedBank,
    observed: &[FetchedAccount],
    clock: &Clock,
) -> MarginfiResult<(OrderRates, I80F48, I80F48)> {
    let (mut asset, mut liability) = (None, None);
    for balance in account
        .lending_account
        .balances
        .iter()
        .filter(|b| b.is_active() && order.tags.contains(&b.tag))
    {
        match balance
            .get_side()
            .ok_or_else(|| error!(MarginfiError::IllegalBalanceState))?
        {
            BalanceSide::Assets => asset = Some(balance),
            BalanceSide::Liabilities => liability = Some(balance),
        }
    }
    let asset = asset.ok_or(MarginfiError::LendingAccountBalanceNotFound)?;
    let liability = liability.ok_or(MarginfiError::LendingAccountBalanceNotFound)?;
    check!(
        asset.bank_pk == asset_bank.bank.key,
        MarginfiError::InvalidBankAccount
    );
    let pair = [asset.bank_pk, liability.bank_pk];
    let mut observed = observed
        .iter()
        .map(|fetched| {
            if pair.contains(&fetched.key) {
                accrued(fetched, group, clock)
            } else {
                Ok(fetched.clone())
            }
        })
        .collect::<MarginfiResult<Vec<_>>>()?;
    let debt = observed
        .iter()
        .find(|fetched| fetched.key == liability.bank_pk)
        .ok_or(MarginfiError::BankAccountNotFound)?;
    let debt = bank_state(debt)?;
    let rates = OrderRates {
        supply_apr: supply_rate_at(&accrued_block(asset_bank, group, clock)?, 0, clock)?,
        borrow_apr: borrow_rate_at(&debt, group, 0)?,
        premium_apr: liability
            .premium_apr(&liability.bank_pk, &debt)
            .ok_or(MarginfiError::InvalidBankAccount)?,
    };

    let health_ais = account_infos(&mut observed);
    let (assets, liabilities, asset_count, liability_count) =
        get_tagged_account_health_components(account, &health_ais, &order.tags, clock)?;
    check!(
        asset_count == 1 && liability_count == 1,
        MarginfiError::InvalidAssetOrLiabilitiesCount
    );
    Ok((rates, assets, liabilities))
}

/// What one accounting token of `bank` is worth in tokens of its mint: its venue's exchange
/// rate, and one for a native bank.
pub fn venue_multiplier(bank: &FetchedBank, clock: &Clock) -> MarginfiResult<I80F48> {
    read_bank(bank, |state, block| {
        rate::venue_multiplier(state, block.oracles, clock)
    })
}

/// Native tokens `bank` can still take as a deposit: under its own limit, and for a bank on a
/// venue under the venue's too. `u64::MAX` with no limit.
pub fn deposit_room(bank: &FetchedBank, clock: &Clock) -> MarginfiResult<u64> {
    read_bank(bank, |state, block| {
        if !is_integration_asset_tag(state.config.asset_tag) {
            return state.get_remaining_deposit_capacity();
        }
        let multiplier = rate::venue_multiplier(state, block.oracles, clock)?;
        let capacity = deposit_capacity_of(state, multiplier, block.oracles, clock)?;
        // The capacity is in whole tokens. Ten to the mint's decimals turns it to native ones.
        let native = capacity.saturating_mul(EXP_10_I80F48[state.mint_decimals as usize]);
        Ok(native.checked_to_num::<u64>().unwrap_or(u64::MAX))
    })
}

/// Whether `bank` can take a deposit of `amount` native tokens, under its own limit and its
/// venue's.
pub fn has_room(bank: &FetchedBank, amount: u64, clock: &Clock) -> MarginfiResult<bool> {
    Ok(deposit_room(bank, clock)? >= amount)
}

/// What `shares` of `bank` are worth in native tokens of its mint, through the exchange rate of
/// a bank on a venue.
pub fn deposit_held(bank: &FetchedBank, shares: I80F48, clock: &Clock) -> MarginfiResult<I80F48> {
    read_bank(bank, |state, block| {
        DestinationUnits::of(state, block.oracles, clock)?
            .mint_units(state, state.get_asset_amount(shares)?)
    })
}

/// The rounding a fill's leg through `bank` may leave, in native tokens of its mint.
pub fn fill_dust(bank: &FetchedBank, clock: &Clock) -> MarginfiResult<I80F48> {
    read_bank(bank, |state, block| {
        DestinationUnits::of(state, block.oracles, clock)?.dust()
    })
}

/// Native tokens `bank`'s venue can pay out as it stands: its supply less its borrows, without
/// the venue's own withdrawal caps. `None` for a native bank.
pub fn venue_available_liquidity(bank: &FetchedBank, clock: &Clock) -> MarginfiResult<Option<u64>> {
    read_bank(bank, |state, block| {
        let tag = state.config.asset_tag;
        if !is_integration_asset_tag(tag) {
            return Ok(None);
        }
        let venue =
            venue_ai(state, block.oracles).ok_or(MarginfiError::WrongNumberOfOracleAccounts)?;
        let native = match tag {
            ASSET_TAG_KAMINO => {
                let loader = load_kamino_reserve(&state.config, venue)?;
                let reserve = loader.load()?;
                check!(!reserve.is_stale(clock.slot), MarginfiError::ReserveStale);
                reserve.available_amount
            }
            ASSET_TAG_DRIFT => {
                let loader = load_drift_spot_market(&state.config, venue)?;
                let market = loader.load()?;
                check_drift_market_fresh(&market, clock)?;
                market.available_liquidity().ok_or_else(math_error!())?
            }
            ASSET_TAG_JUPLEND => {
                let (_, reserve) =
                    load_juplend_reserve(&state.config, venue, block.token_reserve, clock)?;
                reserve.available_liquidity().ok_or_else(math_error!())?
            }
            _ => return err!(MarginfiError::InvalidOracleSetup),
        };
        Ok(Some(native))
    })
}

/// Native tokens `bank` could pay out before a withdrawal of `withdrawn` from it: what it can pay
/// out as it stands, its venue's for a bank on a venue, plus `withdrawn`.
pub fn payable(bank: &FetchedBank, withdrawn: I80F48, clock: &Clock) -> MarginfiResult<I80F48> {
    let liquid = match venue_available_liquidity(bank, clock)? {
        Some(native) => I80F48::from_num(native),
        None => available_liquidity(&bank_state(&bank.bank)?).ok_or_else(math_error!())?,
    };
    Ok(liquid.checked_add(withdrawn).ok_or_else(math_error!())?)
}

/// The USD worth of `amount` native units of `bank`'s accounting token at the `bias` end of its
/// oracle price band. The program prices collateral a close sells high and the debt it repays low.
pub fn value_at(
    bank: &FetchedBank,
    amount: I80F48,
    bias: PriceBias,
    clock: &Clock,
) -> MarginfiResult<I80F48> {
    read_bank(bank, |state, block| {
        let price = oracle_price(state, block.oracles, bias, clock)?;
        calc_value(amount, price, state.get_balance_decimals(), None)
    })
}

/// `account` with a balance in each bank an open moves, as the first fill leaves it. The readers
/// of an open take it with its health accounts, in its balance order, and read both banks there.
pub fn account_for_open(
    order: &BorrowOrder,
    destination: Option<Pubkey>,
    account: &MarginfiAccount,
) -> MarginfiResult<MarginfiAccount> {
    let mut account = *account;
    for bank in [Some(order.bank), destination].iter().flatten() {
        if account.lending_account.get_balance(bank).is_none() {
            let slot = account
                .lending_account
                .get_first_empty_balance()
                .ok_or(MarginfiError::LendingAccountBalanceSlotsFull)?;
            let balance = &mut account.lending_account.balances[slot];
            balance.set_active(true);
            balance.bank_pk = *bank;
        }
    }
    account.lending_account.sort_balances();
    Ok(account)
}

/// An account as the legs of an open leave it.
struct Opened {
    account: MarginfiAccount,
    /// Its health accounts, with the banks the open moves accrued and its deposit counted.
    observed: Vec<FetchedAccount>,
    /// The order's bank, accrued.
    bank: Bank,
    /// The liability shares the borrow books.
    borrowed: I80F48,
}

/// `account` and its health accounts as the legs of an open of `fill` native tokens leave them.
/// The order's bank is read from `observed`. `destination` is as [`room_after_open`] takes it.
fn opened(
    order: &BorrowOrder,
    destination: Option<(Pubkey, I80F48)>,
    account: &MarginfiAccount,
    group: &MarginfiGroup,
    observed: &[FetchedAccount],
    clock: &Clock,
    fill: u64,
) -> MarginfiResult<Opened> {
    let moved = [Some(order.bank), destination.map(|(key, _)| key)];
    let mut observed = observed
        .iter()
        .map(|fetched| {
            if moved.contains(&Some(fetched.key)) {
                accrued(fetched, group, clock)
            } else {
                Ok(fetched.clone())
            }
        })
        .collect::<MarginfiResult<Vec<_>>>()?;
    let bank = observed
        .iter()
        .find(|fetched| fetched.key == order.bank)
        .ok_or(MarginfiError::BankAccountNotFound)?;
    let bank = bank_state(bank)?;

    let mut account = *account;
    let balances = &mut account.lending_account;
    let debt = balances
        .position_of(&order.bank)
        .ok_or(MarginfiError::LendingAccountBalanceNotFound)?;
    let borrowed = bank.get_liability_shares(I80F48::from_num(fill))?;
    let balance = &mut balances.balances[debt];
    let held: I80F48 = balance.liability_shares.into();
    // The borrow leg claims the premium the debt has run up before it adds to it.
    if bank.get_flag(PREMIUM_ACTIVE) && held.is_positive_with_tolerance(ZERO_AMOUNT_THRESHOLD) {
        let owed = bank.get_liability_amount(held)?;
        balance.claim_premium(owed, bank.premium_activated_at, clock.unix_timestamp as u64)?;
    }
    balance.liability_shares = held.checked_add(borrowed).ok_or_else(math_error!())?.into();

    if let Some((destination, deposited)) = destination {
        let deposit = balances
            .position_of(&destination)
            .ok_or(MarginfiError::LendingAccountBalanceNotFound)?;
        let held = &mut balances.balances[deposit].asset_shares;
        *held = I80F48::from(*held)
            .checked_add(deposited)
            .ok_or_else(math_error!())?
            .into();
        // The deposit leg grows the bank's total, which the weight of a bank past its init limit
        // reads.
        let fetched = observed
            .iter_mut()
            .find(|fetched| fetched.key == destination)
            .ok_or(MarginfiError::BankAccountNotFound)?;
        let mut state = bank_state(fetched)?;
        state.total_asset_shares = I80F48::from(state.total_asset_shares)
            .checked_add(deposited)
            .ok_or_else(math_error!())?
            .into();
        fetched.data[8..8 + std::mem::size_of::<Bank>()]
            .copy_from_slice(bytemuck::bytes_of(&state));
    }
    Ok(Opened {
        account,
        observed,
        bank,
        borrowed,
    })
}

/// `account`'s weighted assets and liabilities at `requirement`, at the oracle prices as of
/// `clock`. The program refuses an account whose assets are under its liabilities.
pub fn health_totals(
    account: &MarginfiAccount,
    group: &MarginfiGroup,
    observed: &[FetchedAccount],
    requirement: RequirementType,
    clock: &Clock,
) -> MarginfiResult<(I80F48, I80F48)> {
    let mut observed = observed.to_vec();
    let health_ais = account_infos(&mut observed);
    get_health_components(
        account,
        group,
        &health_ais,
        requirement,
        &mut None,
        HealthPriceMode::Client(clock.clone()),
        &mut None,
    )
}

/// `account`'s weighted assets and liabilities at initial health once an open of `fill` native
/// tokens lands. `account`, `observed` and `destination` are as [`room_after_open`] takes them.
pub fn health_after_open(
    order: &BorrowOrder,
    destination: Option<(Pubkey, I80F48)>,
    account: &MarginfiAccount,
    group: &MarginfiGroup,
    observed: &[FetchedAccount],
    clock: &Clock,
    fill: u64,
) -> MarginfiResult<(I80F48, I80F48)> {
    let opened = opened(order, destination, account, group, observed, clock, fill)?;
    health_totals(
        &opened.account,
        group,
        &opened.observed,
        RequirementType::Initial,
        clock,
    )
}

/// The room an open of `fill` native tokens leaves under the health buffer, `None` past it.
/// `destination` is the bank it deposits into and the asset shares the deposit books there.
pub fn room_after_open(
    order: &BorrowOrder,
    destination: Option<(Pubkey, I80F48)>,
    account: &MarginfiAccount,
    group: &MarginfiGroup,
    observed: &[FetchedAccount],
    clock: &Clock,
    fill: u64,
) -> MarginfiResult<Option<u64>> {
    let Opened {
        mut account,
        mut observed,
        borrowed,
        ..
    } = opened(order, destination, account, group, observed, clock, fill)?;
    let health_ais = account_infos(&mut observed);
    let price_mode = || HealthPriceMode::Client(clock.clone());
    let initial = get_health_components(
        &account,
        group,
        &health_ais,
        RequirementType::Initial,
        &mut None,
        price_mode(),
        &mut None,
    )?;
    let (asset_bank, deposited) = destination.unwrap_or_default();
    room_under_health_buffer(
        &mut account,
        group,
        &health_ais,
        &order.bank,
        &asset_bank,
        borrowed,
        deposited,
        fill,
        initial,
        price_mode,
    )
}

/// The collateral mix the end of an open prices `account`'s premium on, from Initial health at
/// the oracle prices as of `clock`. Refused, as the open is, when a leg cannot be priced.
pub fn premium_scratch(
    account: &MarginfiAccount,
    group: &MarginfiGroup,
    observed: &[FetchedAccount],
    clock: &Clock,
) -> MarginfiResult<PremiumScratch> {
    let mut observed = observed.to_vec();
    let health_ais = account_infos(&mut observed);
    let mut scratch = PremiumScratch::default();
    get_health_components(
        account,
        group,
        &health_ais,
        RequirementType::Initial,
        &mut None,
        HealthPriceMode::Client(clock.clone()),
        &mut Some(&mut scratch),
    )?;
    check!(
        !scratch.refresh_unavailable(),
        MarginfiError::PremiumSnapshotUnavailable
    );
    Ok(scratch)
}

/// The premium APR the order's debt pays once an open of `fill` native tokens lands, on the
/// collateral mix the end of the open prices. Its inputs are as [`room_after_open`] takes them.
pub fn premium_apr_after_open(
    order: &BorrowOrder,
    destination: Option<(Pubkey, I80F48)>,
    account: &MarginfiAccount,
    group: &MarginfiGroup,
    observed: &[FetchedAccount],
    clock: &Clock,
    fill: u64,
) -> MarginfiResult<I80F48> {
    let opened = opened(order, destination, account, group, observed, clock, fill)?;
    if !opened.bank.get_flag(PREMIUM_ACTIVE) {
        return Ok(I80F48::ZERO);
    }
    let scratch = premium_scratch(&opened.account, group, &opened.observed, clock)?;
    let rate = group
        .weighted_premium_rate(scratch.collateral_legs(), opened.bank.premium_tag)
        .ok_or_else(math_error!())?;
    Ok(u32_to_milli(rate))
}

/// Whether the deposit of an open of `fill` native tokens leaves every other debt of `account`
/// that pays a premium at no higher a rate, as the end of the open judges it.
pub fn open_keeps_other_premiums(
    order: &BorrowOrder,
    destination: Option<(Pubkey, I80F48)>,
    account: &MarginfiAccount,
    group: &MarginfiGroup,
    observed: &[FetchedAccount],
    clock: &Clock,
    fill: u64,
) -> MarginfiResult<bool> {
    let Some((asset_bank, _)) = destination else {
        return Ok(true);
    };
    let held_before = account.lending_account.asset_shares_in(&asset_bank);
    let opened = opened(order, destination, account, group, observed, clock, fill)?;
    let scratch = premium_scratch(&opened.account, group, &opened.observed, clock)?;
    let balances = &opened.account.lending_account;
    scratch.deposit_cannot_raise_premium(
        group,
        balances.position_of(&asset_bank),
        held_before,
        balances.position_of(&order.bank),
    )
}

/// The premium rate, in the u32 encoding, a debt tagged `liability_tag` would pay if the
/// collateral at `balance_index` in `scratch` grew by `growth`, a fraction of its value.
pub fn rate_with_collateral_grown(
    scratch: &PremiumScratch,
    group: &MarginfiGroup,
    liability_tag: u16,
    balance_index: Option<usize>,
    growth: I80F48,
) -> MarginfiResult<u32> {
    let added = match balance_index.and_then(|index| scratch.collateral_at(index)) {
        Some(entry) => (
            entry.value.checked_mul(growth).ok_or_else(math_error!())?,
            entry.premium_tag,
        ),
        None => (I80F48::ZERO, PREMIUM_TAG_EMPTY),
    };
    Ok(group
        .weighted_premium_rate(
            scratch.collateral_legs().chain(core::iter::once(added)),
            liability_tag,
        )
        .ok_or_else(math_error!())?)
}

/// The premium APR `account`'s debt in `bank` pays once `amount` more native tokens go into
/// `destination`, whose leg in `scratch` grows by `amount` over what the account holds there.
pub fn premium_apr_after_one_more(
    scratch: &PremiumScratch,
    group: &MarginfiGroup,
    account: &MarginfiAccount,
    bank: &Bank,
    destination: &FetchedBank,
    amount: u64,
    clock: &Clock,
) -> MarginfiResult<I80F48> {
    if !bank.get_flag(PREMIUM_ACTIVE) {
        return Ok(I80F48::ZERO);
    }
    let index = account.lending_account.position_of(&destination.bank.key);
    let held = match index {
        Some(index) => {
            let shares = account.lending_account.balances[index].asset_shares;
            deposit_held(destination, shares.into(), clock)?
        }
        None => I80F48::ZERO,
    };
    let growth = if held > I80F48::ZERO {
        I80F48::from_num(amount)
            .checked_div(held)
            .ok_or_else(math_error!())?
    } else {
        I80F48::ZERO
    };
    let rate = rate_with_collateral_grown(scratch, group, bank.premium_tag, index, growth)?;
    Ok(u32_to_milli(rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bank_account_shorter_than_the_type_is_refused() {
        let fetched = FetchedBank {
            bank: FetchedAccount {
                key: Pubkey::new_unique(),
                owner: crate::ID,
                lamports: 1,
                data: vec![0; 8 + std::mem::size_of::<Bank>() - 1],
            },
            token_reserve: None,
            rewards: vec![],
            oracles: vec![],
        };
        let err = payable(&fetched, I80F48::ZERO, &Clock::default()).unwrap_err();
        assert_eq!(err, error!(MarginfiError::InvalidBankAccount));
    }
}
