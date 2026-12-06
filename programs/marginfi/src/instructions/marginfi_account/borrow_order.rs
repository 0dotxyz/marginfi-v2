//! Borrow orders: a keeper borrows for the user while the order's open triggers are met, and
//! repays once a close trigger is met, from the order's deposit or by selling its collateral.

use super::check_order_close_state;
use crate::{
    check, check_eq,
    events::{
        AccountEventHeader, BorrowOrderCancelledEvent, BorrowOrderClosedEvent,
        BorrowOrderFilledEvent, BorrowOrderPlacedEvent, BorrowOrderRepaidEvent,
        BorrowOrderUpdatedEvent, MarginfiAccountCloseRebalanceOrderEvent,
    },
    ix_utils::{
        validate_borrow_order_instructions, validate_not_cpi_by_stack_height,
        BorrowOrderLegBinding, BorrowOrderSide,
    },
    math_error,
    prelude::*,
    state::{
        bank::BankImpl,
        borrow_order::{
            check_within_dust, close_spread_met, is_supported_borrow_bank, parse_priced_banks,
            premium_apr_after_one_more, priced_bank, reachable_from_collateral,
            reachable_from_deposit, settle_fill, validate_collateral_bank,
            validate_destination_bank, BorrowOrderImpl, BorrowOrderRecordImpl, BorrowOrderTerms,
            DestinationUnits, SupplyAprs,
        },
        marginfi_account::{run_cb_price_gate, LendingAccountImpl, MarginfiAccountImpl},
        marginfi_group::MarginfiGroupImpl,
        premium::MarginfiAccountPremiumImpl,
        rate::{
            accrue_and_take_reading, borrow_rate_at, debt_index_of, rate_at, realized_borrow_apr,
        },
        rebalance::{
            emit_rebalance_order_updated, fee_pool_spendable, init_rebalance_order,
            pay_from_fee_pool, RebalanceOrderImpl,
        },
    },
};
use anchor_lang::prelude::*;
use anchor_spl::associated_token::get_associated_token_address_with_program_id;
use fixed::types::I80F48;
use marginfi_type_crate::{
    constants::{
        BORROW_ORDER_FILL_DUST_ATOMS, BORROW_ORDER_RECORD_SEED, BORROW_ORDER_SEED, FEE_STATE_SEED,
        IS_T22, REBALANCE_FEE_POOL_SEED, REBALANCE_ORDER_SEED,
    },
    types::{
        Bank, BorrowOrder, BorrowOrderRates, BorrowOrderRecord, FeeState, MarginfiAccount,
        MarginfiGroup, OrderTagType, RebalanceOrder, RequirementType, WrappedI80F48,
        ACCOUNT_IN_BORROW_ORDER, ACCOUNT_IN_BORROW_ORDER_INTERNAL, ACCOUNT_IN_ORDER_EXECUTION,
        ACCOUNT_IN_REBALANCE, ORDER_BLOCKING_FLAGS,
    },
};
use std::cell::Ref;

/// Place an order whose borrowed funds are deposited into the one bank passed as a remaining
/// account, and repaid from it once a close trigger is met.
#[allow(clippy::too_many_arguments)]
pub fn place_borrow_order<'info>(
    ctx: Context<'info, PlaceBorrowOrder<'info>>,
    amount: u64,
    open_below_apr: Option<u32>,
    close_above_apr: Option<u32>,
    cooldown_seconds: Option<u32>,
    window_seconds: Option<u32>,
    keeper_tip: Option<u64>,
    open_above_spread: Option<u32>,
    close_below_spread: Option<u32>,
    fill_to_health: Option<bool>,
) -> MarginfiResult {
    check!(
        ctx.remaining_accounts.len() == 1,
        MarginfiError::BorrowOrderInvalidConfig
    );
    let mut account = ctx.accounts.marginfi_account.load_mut()?;
    place(
        ctx.accounts.placement(ctx.bumps.borrow_order),
        &mut account,
        &BorrowOrderTerms {
            amount: Some(amount),
            open_below_apr,
            close_above_apr,
            cooldown_seconds,
            window_seconds,
            keeper_tip,
            open_above_spread,
            close_below_spread,
            fill_to_health,
            ..Default::default()
        },
        ctx.remaining_accounts,
        None,
        None,
    )?;
    Ok(())
}

/// Place an order whose borrowed funds go to the authority's wallet. With a close level, the one
/// remaining account is the bank whose deposit a close sells to repay.
#[allow(clippy::too_many_arguments)]
pub fn place_wallet_borrow_order<'info>(
    ctx: Context<'info, PlaceBorrowOrder<'info>>,
    amount: u64,
    open_below_apr: Option<u32>,
    close_above_apr: Option<u32>,
    cooldown_seconds: Option<u32>,
    window_seconds: Option<u32>,
    keeper_tip: Option<u64>,
    max_slippage: Option<u32>,
    fill_to_health: Option<bool>,
) -> MarginfiResult {
    let collateral_ai = match ctx.remaining_accounts {
        [] => None,
        [collateral_ai] => Some(collateral_ai),
        _ => return err!(MarginfiError::BorrowOrderInvalidConfig),
    };
    let mut account = ctx.accounts.marginfi_account.load_mut()?;
    place(
        ctx.accounts.placement(ctx.bumps.borrow_order),
        &mut account,
        &BorrowOrderTerms {
            amount: Some(amount),
            open_below_apr,
            close_above_apr,
            cooldown_seconds,
            window_seconds,
            keeper_tip,
            max_slippage,
            fill_to_health,
            ..Default::default()
        },
        &[],
        collateral_ai,
        None,
    )?;
    Ok(())
}

/// Place an order whose borrowed funds are deposited into the first of the banks passed as
/// remaining accounts, with the rebalance order that moves the deposit between those banks.
#[allow(clippy::too_many_arguments)]
pub fn place_reverse_borrow_order<'info>(
    ctx: Context<'info, PlaceReverseBorrowOrder<'info>>,
    amount: u64,
    open_below_apr: Option<u32>,
    close_above_apr: Option<u32>,
    cooldown_seconds: Option<u32>,
    window_seconds: Option<u32>,
    keeper_tip: Option<u64>,
    open_above_spread: Option<u32>,
    close_below_spread: Option<u32>,
    fill_to_health: Option<bool>,
    min_improvement: Option<WrappedI80F48>,
    rebalance_cooldown_seconds: Option<u64>,
) -> MarginfiResult {
    let accounts = &ctx.accounts;
    let mut account = accounts.marginfi_account.load_mut()?;
    let destinations = place(
        accounts.placement(ctx.bumps.borrow_order),
        &mut account,
        &BorrowOrderTerms {
            amount: Some(amount),
            open_below_apr,
            close_above_apr,
            cooldown_seconds,
            window_seconds,
            keeper_tip,
            open_above_spread,
            close_below_spread,
            fill_to_health,
            ..Default::default()
        },
        ctx.remaining_accounts,
        None,
        Some(accounts.rebalance_order.key()),
    )?;
    // One tip pays the order's opens and closes and the rebalance order's moves. The moves have no
    // token budget: the deposit moves whole.
    init_rebalance_order(
        &accounts.rebalance_order,
        ctx.bumps.rebalance_order,
        accounts.marginfi_account.key(),
        &mut account,
        accounts.mint.key(),
        destinations,
        min_improvement,
        rebalance_cooldown_seconds,
        0,
        keeper_tip.unwrap_or(0),
        true,
    )
}

/// Initialize the order, count it on `account` and charge the flat fee. An order with no open
/// trigger takes over the account's borrow in the bank. Returns the banks the order lists.
fn place<'info>(
    p: Placement<'_, 'info>,
    account: &mut MarginfiAccount,
    terms: &BorrowOrderTerms,
    destination_ais: &'info [AccountInfo<'info>],
    collateral_ai: Option<&'info AccountInfo<'info>>,
    rebalance_order: Option<Pubkey>,
) -> MarginfiResult<Vec<Pubkey>> {
    let now = Clock::get()?.unix_timestamp;
    let (bank_key, group_key) = (p.bank.key(), p.group.key());
    // The window the order measures over starts counting from this reading at the latest.
    accrue_and_take_reading(p.bank, &*p.group.load()?, now)?;
    let bank = p.bank.load()?;
    check!(
        is_supported_borrow_bank(&bank),
        MarginfiError::BorrowOrderUnsupportedBank
    );
    // The borrow leg refuses a bank the account already lends in.
    check!(
        account.lending_account.asset_shares_in(&bank_key) == I80F48::ZERO,
        MarginfiError::BorrowOrderInvalidConfig
    );

    let destinations = destination_ais
        .iter()
        .map(|destination_ai| {
            validate_destination_bank(account, &group_key, &bank.mint, destination_ai)
        })
        .collect::<MarginfiResult<Vec<Pubkey>>>()?;
    let collateral = collateral_ai
        .map(|collateral_ai| validate_collateral_bank(account, &group_key, collateral_ai))
        .transpose()?;

    // The discriminator lands when the instruction exits, so the event reads the initialized view.
    let placed = {
        let mut order = p.borrow_order.load_init()?;
        order.initialize(
            p.marginfi_account,
            account.authority,
            bank_key,
            terms,
            &destinations,
            collateral,
            rebalance_order,
            p.borrow_order_bump,
        )?;
        if order.has_open_side() {
            check!(
                !bank.has_origination_fee(),
                MarginfiError::BorrowOrderOriginationFee
            );
        } else {
            order.adopt_borrow(account, &bank)?;
            account
                .lending_account
                .tag_balances(&order.tagged_banks(), Some(OrderTagType::Borrow));
        }
        BorrowOrderPlacedEvent::new(
            AccountEventHeader::new(Some(account.authority), p.marginfi_account, account),
            p.borrow_order.key(),
            &order,
        )
    };
    account.increment_active_orders()?;

    let order_init_flat_sol_fee = p.fee_state.load()?.order_init_flat_sol_fee;
    if order_init_flat_sol_fee > 0 {
        anchor_lang::system_program::transfer(
            CpiContext::new(
                p.system_program.key(),
                anchor_lang::system_program::Transfer {
                    from: p.fee_payer.to_account_info(),
                    to: p.global_fee_wallet.to_account_info(),
                },
            ),
            u64::from(order_init_flat_sol_fee),
        )?;
    }

    emit!(placed);
    Ok(destinations)
}

/// Modify a live order in place. `None` fields are left as they are. Remaining accounts replace
/// the banks the order names: every bank it may deposit into, or the one a wallet order sells.
#[allow(clippy::too_many_arguments)]
pub fn update_borrow_order<'info>(
    ctx: Context<'info, UpdateBorrowOrder<'info>>,
    amount: Option<u64>,
    open_below_apr: Option<u32>,
    close_above_apr: Option<u32>,
    cooldown_seconds: Option<u32>,
    window_seconds: Option<u32>,
    keeper_tip: Option<u64>,
    open_above_spread: Option<u32>,
    close_below_spread: Option<u32>,
    max_slippage: Option<u32>,
    fill_to_health: Option<bool>,
) -> MarginfiResult {
    let accounts = &ctx.accounts;
    let mut account = accounts.marginfi_account.load_mut()?;
    check!(
        !account.get_flag(ACCOUNT_IN_BORROW_ORDER | ACCOUNT_IN_REBALANCE),
        MarginfiError::UnexpectedOrderExecutionState
    );
    let mut order = accounts.borrow_order.load_mut()?;
    check!(
        order.is_reverse() == accounts.rebalance_order.is_some(),
        MarginfiError::BorrowOrderRebalanceOrderMismatch
    );
    order.apply(&BorrowOrderTerms {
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
    });
    check!(
        order.fills_to_health() || order.amount >= order.filled,
        MarginfiError::BorrowOrderExceedsRemaining
    );

    let group_key = account.group;
    match ctx.remaining_accounts {
        [] => {}
        [collateral_ai] if order.to_wallet() => {
            order.collateral_bank = validate_collateral_bank(&account, &group_key, collateral_ai)?;
            if order.holds_borrow(&account) {
                account
                    .lending_account
                    .tag_balances(&order.tagged_banks(), Some(OrderTagType::Borrow));
            }
        }
        destination_ais => {
            let mint = accounts.bank.load()?.mint;
            order.forget_emptied_deposit_bank(&account);
            let destinations = destination_ais
                .iter()
                .map(|destination_ai| {
                    validate_destination_bank(&account, &group_key, &mint, destination_ai)
                })
                .collect::<MarginfiResult<Vec<Pubkey>>>()?;
            order.set_destinations(&destinations)?;
        }
    }
    order.validate()?;

    let account_key = accounts.marginfi_account.key();
    if let Some(rebalance_order_loader) = accounts.rebalance_order.as_ref() {
        let mut rebalance_order = rebalance_order_loader.load_mut()?;
        rebalance_order.keeper_tip = order.keeper_tip;
        rebalance_order.set_allowed_banks(order.destinations())?;
        emit_rebalance_order_updated(
            account_key,
            &account,
            rebalance_order_loader.key(),
            &rebalance_order,
        );
    }
    emit!(BorrowOrderUpdatedEvent::new(
        AccountEventHeader::new(Some(account.authority), account_key, &account),
        accounts.borrow_order.key(),
        &order,
    ));
    Ok(())
}

/// Cancel an order that holds no borrow: its account closes and its rent goes to `fee_recipient`.
/// A reverse order's rebalance order closes with it.
pub fn cancel_borrow_order(ctx: Context<CloseBorrowOrder>) -> MarginfiResult {
    {
        let account = ctx.accounts.marginfi_account.load()?;
        check!(
            !ctx.accounts.borrow_order.load()?.holds_borrow(&account),
            MarginfiError::BorrowOrderHoldsBorrow
        );
    }
    let (header, filled) = ctx.accounts.release()?;
    emit!(BorrowOrderCancelledEvent {
        header,
        order: ctx.accounts.borrow_order.key(),
        filled,
    });
    Ok(())
}

/// Close an order, whatever it holds, with a reverse order's rebalance order. The account keeps
/// its borrow and its deposit as they are, and nothing repays the borrow afterwards.
pub fn close_borrow_order(ctx: Context<CloseBorrowOrder>) -> MarginfiResult {
    let (header, filled) = ctx.accounts.release()?;
    emit!(BorrowOrderClosedEvent {
        header,
        order: ctx.accounts.borrow_order.key(),
        filled,
    });
    Ok(())
}

/// Gate an open and hand the keeper borrow authority for the rest of the transaction.
pub fn start_borrow_order_open<'info>(
    ctx: Context<'info, StartBorrowOrderFill<'info>>,
) -> MarginfiResult {
    start_fill(ctx, BorrowOrderSide::Open)
}

/// Gate a close and hand the keeper withdraw and repay authority for the rest of the transaction.
pub fn start_borrow_order_close<'info>(
    ctx: Context<'info, StartBorrowOrderFill<'info>>,
) -> MarginfiResult {
    start_fill(ctx, BorrowOrderSide::Close)
}

/// The side's gates, then the record, the in-fill flags, and the pin on the transaction's shape.
fn start_fill<'info>(
    ctx: Context<'info, StartBorrowOrderFill<'info>>,
    side: BorrowOrderSide,
) -> MarginfiResult {
    let clock = Clock::get()?;
    let now = clock.unix_timestamp;
    let accounts = &ctx.accounts;
    let group = accounts.group.load()?;
    accrue_and_take_reading(&accounts.bank, &group, now)?;

    if matches!(side, BorrowOrderSide::Open) {
        let account = accounts.marginfi_account.load()?;
        let mut order = accounts.borrow_order.load_mut()?;
        order.forget_emptied_deposit_bank(&account);
    }

    let binding = {
        let order = accounts.borrow_order.load()?;
        let bank = accounts.bank.load()?;
        let account = accounts.marginfi_account.load()?;
        match side {
            BorrowOrderSide::Open => {
                check!(order.has_open_side(), MarginfiError::BorrowOrderNoOpenSide)
            }
            BorrowOrderSide::Close => check!(
                order.has_close_side(),
                MarginfiError::BorrowOrderNoCloseSide
            ),
        }
        check!(
            order.cooldown_elapsed(now),
            MarginfiError::BorrowOrderCooldown
        );
        let pre_liability_shares = account.lending_account.liability_shares_in(&order.bank);
        // The smoothed condition: what the bank has actually charged over the order's window.
        let realized_apr = realized_borrow_apr(
            &bank,
            order.window_seconds,
            debt_index_of(&bank, I80F48::ONE)?,
            now,
        )?;
        let premium_apr = account.premium_apr_in(&accounts.bank)?;
        let asset_bank = match accounts.asset_bank.as_ref() {
            Some(bank) => Some((bank.key(), bank.load()?.config.asset_tag)),
            None => None,
        };

        let (asset_bank, wallet_destination) = match side {
            BorrowOrderSide::Open => {
                check!(
                    order.fills_to_health() || order.remaining() > 0,
                    MarginfiError::BorrowOrderExceedsRemaining
                );
                check!(
                    !bank.has_origination_fee(),
                    MarginfiError::BorrowOrderOriginationFee
                );
                // The bank's rate alone. `end` adds the premium the finished position pays, and
                // judges an open spread once the deposit has landed.
                check!(
                    order.open_above_spread > 0
                        || order.under_open_level(realized_apr, I80F48::ZERO),
                    MarginfiError::BorrowOrderRateNotLowEnough
                );
                // Nothing else observes where a borrow's tokens go, so the leg is pinned to the ATA.
                let wallet = order.to_wallet().then(|| {
                    let token_program = if bank.flags & IS_T22 != 0 {
                        anchor_spl::token_2022::ID
                    } else {
                        anchor_spl::token::ID
                    };
                    get_associated_token_address_with_program_id(
                        &account.authority,
                        &bank.mint,
                        &token_program,
                    )
                });
                // A fill joins the order's deposit. With none, it uses the first listed bank.
                check!(
                    wallet.is_some()
                        || asset_bank.is_some_and(|(bank, _)| order.may_deposit_into(&bank)),
                    MarginfiError::BorrowOrderLegBankMismatch
                );
                (asset_bank.filter(|_| wallet.is_none()), wallet)
            }
            BorrowOrderSide::Close => {
                check!(
                    order.closable_shares(pre_liability_shares) > I80F48::ZERO,
                    MarginfiError::BorrowOrderNothingToClose
                );
                // The window's average and the rate right now, each with the premium the debt
                // pays, must both sit over the level, or both leave less than the close spread.
                let spot_apr = borrow_rate_at(&bank, &group, 0)?;
                let over_level = order.over_close_level(realized_apr, premium_apr)
                    && order.over_close_level(spot_apr, premium_apr);
                check!(
                    over_level
                        || close_spread_met(
                            &order,
                            ctx.remaining_accounts,
                            &accounts.group,
                            realized_apr,
                            spot_apr,
                            premium_apr,
                            &clock,
                        )?,
                    MarginfiError::BorrowOrderRateNotHighEnough
                );
                let source = order.close_source();
                check!(
                    source != Pubkey::default()
                        && asset_bank.is_some_and(|(bank, _)| bank == source),
                    MarginfiError::BorrowOrderLegBankMismatch
                );
                // A sale trades at oracle prices. Both of its banks are gated here, while the
                // account still holds a balance in each.
                if order.sells_collateral() {
                    run_cb_price_gate(&account, ctx.remaining_accounts)?;
                }
                (asset_bank, None)
            }
        };

        let mut record = accounts.borrow_order_record.load_init()?;
        record.order = accounts.borrow_order.key();
        record.executor = accounts.executor.key();
        record.kind = match side {
            BorrowOrderSide::Open => BorrowOrderRecord::RECORD_OPEN,
            BorrowOrderSide::Close => BorrowOrderRecord::RECORD_CLOSE,
        };
        let banks = [
            order.bank,
            asset_bank.map_or(Pubkey::default(), |(bank, _)| bank),
        ];
        record.asset_bank = banks[1];
        record.pre_liability_shares = pre_liability_shares.into();
        record.pre_asset_shares = account.lending_account.asset_shares_in(&banks[1]).into();
        record.realized_apr = realized_apr.into();
        record.premium_apr = premium_apr.into();
        record.pre_collected_premium = bank.collected_premium_outstanding;
        record.snapshot_others(&account, &banks)?;

        BorrowOrderLegBinding {
            side,
            marginfi_account: accounts.marginfi_account.key(),
            bank: order.bank,
            asset_bank,
            wallet_destination,
            sells_collateral: matches!(side, BorrowOrderSide::Close) && order.sells_collateral(),
        }
    };

    // A fill between two marginfi banks of one mint moves nothing out of the protocol.
    let mut flags = ACCOUNT_IN_BORROW_ORDER;
    if binding.asset_bank.is_some() && !binding.sells_collateral {
        flags |= ACCOUNT_IN_BORROW_ORDER_INTERNAL;
    }
    accounts.marginfi_account.load_mut()?.set_flag(flags, false);
    validate_borrow_order_instructions(&accounts.instruction_sysvar, &binding)
}

/// Prove the open took all the order's triggers admit, deposited it where the order says, and
/// left the account at initial health.
pub fn end_borrow_order_open<'info>(
    ctx: Context<'info, EndBorrowOrderFill<'info>>,
) -> MarginfiResult {
    let accounts = &ctx.accounts;
    let record = accounts.record_of(BorrowOrderRecord::RECORD_OPEN)?;
    let clock = Clock::get()?;
    let (priced, health_obs) = parse_priced_banks(
        &*accounts.borrow_order.load()?,
        &record,
        ctx.remaining_accounts,
        &accounts.group.key(),
    )?;

    // The health pass reprices the premium the finished position pays, which the level checks read.
    let premium_scratch = settle_fill(
        &mut *accounts.marginfi_account.load_mut()?,
        &*accounts.group.load()?,
        health_obs,
        RequirementType::Initial,
        clock.unix_timestamp,
    )?;

    let (delivered, total, filled, remaining, spot_apr_after, premium_apr) = {
        let mut account = accounts.marginfi_account.load_mut()?;
        let mut order = accounts.borrow_order.load_mut()?;
        let bank = accounts.bank.load()?;
        let group = accounts.group.load()?;

        // The debt delta is what the leg delivered: `start` admits no origination fee.
        let borrowed_shares = account
            .lending_account
            .liability_shares_in(&order.bank)
            .checked_sub(record.pre_liability_shares.into())
            .ok_or_else(math_error!())?;
        let delivered = bank.get_liability_amount(borrowed_shares)?;
        let delivered_atoms: u64 = delivered.round().to_num();
        let pre_asset_shares: I80F48 = record.pre_asset_shares.into();
        let deposited_shares = account
            .lending_account
            .asset_shares_in(&record.asset_bank)
            .checked_sub(pre_asset_shares)
            .ok_or_else(math_error!())?;
        let room = if order.fills_to_health() {
            order.check_fill_to_health(
                &mut account,
                &group,
                health_obs,
                &record.asset_bank,
                borrowed_shares,
                deposited_shares,
                delivered_atoms,
            )?
        } else {
            0
        };
        let total = order.open_total(delivered_atoms, room);
        let granule = BorrowOrder::granule_of(total);
        check!(
            delivered_atoms >= order.open_floor(total),
            MarginfiError::BorrowOrderFillBelowGranule
        );

        let realized_apr: I80F48 = record.realized_apr.into();
        let premium_apr = account.premium_apr_in(&accounts.bank)?;
        let spot_apr_after = borrow_rate_at(&bank, &group, 0)?;
        // The destination's side: its units, and what it pays when the order has a spread.
        let destination = if order.to_bank() {
            let destination = accounts.bound_asset_bank(&record)?.load()?;
            let block = priced_bank(&priced, &record.asset_bank)?;
            let units = DestinationUnits::of(&destination, block.oracles, &clock)?;
            Some((destination, block, units))
        } else {
            None
        };
        let supply = destination
            .as_ref()
            .filter(|_| order.has_spread())
            .map(|(destination, block, units)| {
                SupplyAprs::of(destination, block, units, order.window_seconds, &clock)
            })
            .transpose()?;
        let realized = BorrowOrderRates {
            borrow_apr: realized_apr,
            supply_apr: supply.and_then(|supply| supply.realized),
        };
        let left = BorrowOrderRates {
            borrow_apr: spot_apr_after,
            supply_apr: supply.map(|supply| supply.spot),
        };
        if !order.may_open(realized, left, premium_apr) {
            // A window whose own rates refuse the open refuses every size of fill.
            return if order.may_open(realized, realized, premium_apr) {
                err!(MarginfiError::BorrowOrderFillOvershoots)
            } else {
                err!(MarginfiError::BorrowOrderRateNotLowEnough)
            };
        }
        let one_more = I80F48::from_num(granule);
        let mut maximal = delivered_atoms.saturating_add(granule)
            >= total.saturating_sub(order.filled)
            || one_more > bank.get_available_liquidity()?
            || granule > bank.get_remaining_borrow_capacity()?;
        let mut next_premium_apr = premium_apr;

        if let Some((destination, block, units)) = &destination {
            check_within_dust(
                units.mint_units(destination, destination.get_asset_amount(deposited_shares)?)?,
                delivered,
                units.dust()?,
            )?;
            // The deposit may not raise the premium a debt other than the order's own pays.
            let balances = &account.lending_account;
            check!(
                premium_scratch.deposit_cannot_raise_premium(
                    &group,
                    balances.position_of(&record.asset_bank),
                    pre_asset_shares,
                    balances.position_of(&order.bank),
                )?,
                MarginfiError::BorrowOrderRaisesPremium
            );
            maximal |= !units.has_room(destination, block.oracles, granule, &clock)?;
            if !maximal {
                next_premium_apr = premium_apr_after_one_more(
                    &premium_scratch,
                    &group,
                    &account,
                    &bank,
                    &record.asset_bank,
                    destination,
                    units,
                    granule,
                )?;
            }
        }
        // One more granule would not have fit.
        if !maximal {
            let supply_apr = match &destination {
                Some((destination, block, _)) if supply.is_some() => Some(rate_at(
                    destination,
                    block.oracles,
                    block.token_reserve,
                    block.rewards,
                    granule,
                    &clock,
                )?),
                _ => None,
            };
            let next = BorrowOrderRates {
                borrow_apr: borrow_rate_at(&bank, &group, granule)?,
                supply_apr,
            };
            check!(
                !order.may_open(realized, next, next_premium_apr),
                MarginfiError::BorrowOrderFillNotMaximal
            );
        }

        record.verify_others_unchanged(&account, &[order.bank, record.asset_bank])?;
        order.record_fill(
            delivered_atoms,
            borrowed_shares,
            record.asset_bank,
            clock.unix_timestamp,
        )?;
        account
            .lending_account
            .tag_balances(&order.tagged_banks(), Some(OrderTagType::Borrow));
        (
            delivered_atoms,
            total,
            order.filled,
            total.saturating_sub(order.filled),
            spot_apr_after,
            premium_apr,
        )
    };

    accounts.pay_keeper_tip(ctx.bumps.fee_pool, delivered, total)?;

    let account = accounts.marginfi_account.load()?;
    emit!(BorrowOrderFilledEvent {
        header: AccountEventHeader::new(
            Some(accounts.executor.key()),
            accounts.marginfi_account.key(),
            &account,
        ),
        order: accounts.borrow_order.key(),
        bank: accounts.bank.key(),
        destination_bank: record.asset_bank,
        executor: accounts.executor.key(),
        amount: delivered,
        filled,
        remaining,
        realized_apr: record.realized_apr,
        spot_apr_after: spot_apr_after.into(),
        premium_apr: premium_apr.into(),
    });
    Ok(())
}

/// Prove the close repaid all its source could cover and no more than the order owes, took no
/// more from the source than the payment allows, and left the account at maintenance health.
pub fn end_borrow_order_close<'info>(
    ctx: Context<'info, EndBorrowOrderFill<'info>>,
) -> MarginfiResult {
    let accounts = &ctx.accounts;
    let record = accounts.record_of(BorrowOrderRecord::RECORD_CLOSE)?;
    let clock = Clock::get()?;
    let (priced, health_obs) = parse_priced_banks(
        &*accounts.borrow_order.load()?,
        &record,
        ctx.remaining_accounts,
        &accounts.group.key(),
    )?;

    let (paid, amount, filled) = {
        let account = accounts.marginfi_account.load()?;
        let mut order = accounts.borrow_order.load_mut()?;
        let bank = accounts.bank.load()?;

        let repaid_shares = I80F48::from(record.pre_liability_shares)
            .checked_sub(account.lending_account.liability_shares_in(&order.bank))
            .ok_or_else(math_error!())?;
        let repaid = bank.get_liability_amount(repaid_shares)?;
        // The repay leg settles premium ahead of principal; it counts as paid, not as debt retired.
        let premium_settled = I80F48::from(bank.collected_premium_outstanding)
            .checked_sub(record.pre_collected_premium.into())
            .ok_or_else(math_error!())?;
        let paid = repaid
            .checked_add(premium_settled)
            .ok_or_else(math_error!())?;
        check!(paid > I80F48::ZERO, MarginfiError::BorrowOrderFillMismatch);
        let closable =
            bank.get_liability_amount(order.closable_shares(record.pre_liability_shares.into()))?;
        check!(
            repaid <= closable + I80F48::from_num(BORROW_ORDER_FILL_DUST_ATOMS),
            MarginfiError::BorrowOrderExceedsRemaining
        );

        let source = accounts.bound_asset_bank(&record)?.load()?;
        let block = priced_bank(&priced, &record.asset_bank)?;
        let pre_asset_shares: I80F48 = record.pre_asset_shares.into();
        let post_asset_shares = account.lending_account.asset_shares_in(&record.asset_bank);
        let (reachable, dust) = if order.sells_collateral() {
            reachable_from_collateral(
                &order,
                &bank,
                priced_bank(&priced, &order.bank)?,
                &source,
                block,
                pre_asset_shares,
                post_asset_shares,
                paid,
                closable,
                &clock,
            )?
        } else {
            reachable_from_deposit(
                &source,
                block,
                pre_asset_shares,
                post_asset_shares,
                paid,
                closable,
                &clock,
            )?
        };
        check!(
            reachable > I80F48::ZERO,
            MarginfiError::BorrowOrderNothingToClose
        );
        check!(
            paid + dust >= I80F48::from_num(order.close_floor(reachable)),
            MarginfiError::BorrowOrderCloseIncomplete
        );

        record.verify_others_unchanged(&account, &[order.bank, record.asset_bank])?;
        order.record_repay(
            repaid_shares,
            record.pre_liability_shares.into(),
            clock.unix_timestamp,
        )?;
        (paid.round().to_num::<u64>(), order.amount, order.filled)
    };

    settle_fill(
        &mut *accounts.marginfi_account.load_mut()?,
        &*accounts.group.load()?,
        health_obs,
        RequirementType::Maintenance,
        clock.unix_timestamp,
    )?;
    accounts.pay_keeper_tip(ctx.bumps.fee_pool, paid, amount)?;

    let account = accounts.marginfi_account.load()?;
    emit!(BorrowOrderRepaidEvent {
        header: AccountEventHeader::new(
            Some(accounts.executor.key()),
            accounts.marginfi_account.key(),
            &account,
        ),
        order: accounts.borrow_order.key(),
        bank: accounts.bank.key(),
        source_bank: record.asset_bank,
        executor: accounts.executor.key(),
        amount: paid,
        filled,
        realized_apr: record.realized_apr,
        premium_apr: record.premium_apr,
    });
    Ok(())
}

/// The accounts every kind of placement shares.
struct Placement<'a, 'info> {
    group: &'a AccountLoader<'info, MarginfiGroup>,
    marginfi_account: Pubkey,
    bank: &'a AccountLoader<'info, Bank>,
    borrow_order: &'a AccountLoader<'info, BorrowOrder>,
    borrow_order_bump: u8,
    fee_state: &'a AccountLoader<'info, FeeState>,
    global_fee_wallet: &'a UncheckedAccount<'info>,
    fee_payer: &'a Signer<'info>,
    system_program: &'a Program<'info, System>,
}

#[derive(Accounts)]
pub struct PlaceBorrowOrder<'info> {
    #[account(constraint = !group.load()?.is_protocol_paused() @ MarginfiError::ProtocolPaused)]
    pub group: AccountLoader<'info, MarginfiGroup>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        has_one = authority @ MarginfiError::Unauthorized,
        constraint = !marginfi_account.load()?.get_flag(
            ORDER_BLOCKING_FLAGS | ACCOUNT_IN_ORDER_EXECUTION | ACCOUNT_IN_REBALANCE
                | ACCOUNT_IN_BORROW_ORDER
        ) @ MarginfiError::UnexpectedOrderExecutionState,
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    pub authority: Signer<'info>,

    #[account(mut, has_one = group @ MarginfiError::InvalidGroup)]
    pub bank: AccountLoader<'info, Bank>,

    #[account(
        init,
        payer = fee_payer,
        space = 8 + BorrowOrder::LEN,
        seeds = [
            BORROW_ORDER_SEED.as_bytes(),
            marginfi_account.key().as_ref(),
            bank.key().as_ref(),
        ],
        bump,
    )]
    pub borrow_order: AccountLoader<'info, BorrowOrder>,

    #[account(
        seeds = [FEE_STATE_SEED.as_bytes()],
        bump,
        has_one = global_fee_wallet @ MarginfiError::InvalidFeeWallet
    )]
    pub fee_state: AccountLoader<'info, FeeState>,

    /// CHECK: validated against the fee state.
    #[account(mut)]
    pub global_fee_wallet: UncheckedAccount<'info>,

    #[account(mut)]
    pub fee_payer: Signer<'info>,
    pub system_program: Program<'info, System>,
}

/// `PlaceBorrowOrder` plus the rebalance order a reverse order is placed with.
#[derive(Accounts)]
pub struct PlaceReverseBorrowOrder<'info> {
    #[account(constraint = !group.load()?.is_protocol_paused() @ MarginfiError::ProtocolPaused)]
    pub group: AccountLoader<'info, MarginfiGroup>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        has_one = authority @ MarginfiError::Unauthorized,
        constraint = !marginfi_account.load()?.get_flag(
            ORDER_BLOCKING_FLAGS | ACCOUNT_IN_ORDER_EXECUTION | ACCOUNT_IN_REBALANCE
                | ACCOUNT_IN_BORROW_ORDER
        ) @ MarginfiError::UnexpectedOrderExecutionState,
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    pub authority: Signer<'info>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        has_one = mint @ MarginfiError::InvalidBankAccount
    )]
    pub bank: AccountLoader<'info, Bank>,

    /// CHECK: the bank's mint, which seeds the rebalance order.
    pub mint: UncheckedAccount<'info>,

    #[account(
        init,
        payer = fee_payer,
        space = 8 + BorrowOrder::LEN,
        seeds = [
            BORROW_ORDER_SEED.as_bytes(),
            marginfi_account.key().as_ref(),
            bank.key().as_ref(),
        ],
        bump,
    )]
    pub borrow_order: AccountLoader<'info, BorrowOrder>,

    #[account(
        init,
        payer = fee_payer,
        space = 8 + RebalanceOrder::LEN,
        seeds = [
            REBALANCE_ORDER_SEED.as_bytes(),
            marginfi_account.key().as_ref(),
            mint.key().as_ref(),
        ],
        bump,
    )]
    pub rebalance_order: AccountLoader<'info, RebalanceOrder>,

    #[account(
        seeds = [FEE_STATE_SEED.as_bytes()],
        bump,
        has_one = global_fee_wallet @ MarginfiError::InvalidFeeWallet
    )]
    pub fee_state: AccountLoader<'info, FeeState>,

    /// CHECK: validated against the fee state.
    #[account(mut)]
    pub global_fee_wallet: UncheckedAccount<'info>,

    #[account(mut)]
    pub fee_payer: Signer<'info>,
    pub system_program: Program<'info, System>,
}

macro_rules! impl_placement {
    ($accounts:ident) => {
        impl<'info> $accounts<'info> {
            fn placement(&self, borrow_order_bump: u8) -> Placement<'_, 'info> {
                Placement {
                    group: &self.group,
                    marginfi_account: self.marginfi_account.key(),
                    bank: &self.bank,
                    borrow_order: &self.borrow_order,
                    borrow_order_bump,
                    fee_state: &self.fee_state,
                    global_fee_wallet: &self.global_fee_wallet,
                    fee_payer: &self.fee_payer,
                    system_program: &self.system_program,
                }
            }
        }
    };
}
impl_placement!(PlaceBorrowOrder);
impl_placement!(PlaceReverseBorrowOrder);

#[derive(Accounts)]
pub struct UpdateBorrowOrder<'info> {
    #[account(mut, has_one = authority @ MarginfiError::Unauthorized)]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    pub authority: Signer<'info>,

    #[account(
        mut,
        has_one = marginfi_account @ MarginfiError::Unauthorized,
        has_one = authority @ MarginfiError::Unauthorized,
        has_one = bank @ MarginfiError::InvalidBankAccount
    )]
    pub borrow_order: AccountLoader<'info, BorrowOrder>,

    pub bank: AccountLoader<'info, Bank>,

    /// The rebalance order a reverse order was placed with, which takes the order's tip and banks.
    /// Omitted for any other order.
    #[account(
        mut,
        address = borrow_order.load()?.rebalance_order
            @ MarginfiError::BorrowOrderRebalanceOrderMismatch
    )]
    pub rebalance_order: Option<AccountLoader<'info, RebalanceOrder>>,
    // The banks that replace the ones the order names follow in remaining_accounts.
}

/// Shared by `cancel_borrow_order` and `close_borrow_order`.
#[derive(Accounts)]
pub struct CloseBorrowOrder<'info> {
    #[account(mut, has_one = authority @ MarginfiError::Unauthorized)]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    pub authority: Signer<'info>,

    #[account(
        mut,
        has_one = marginfi_account @ MarginfiError::Unauthorized,
        has_one = authority @ MarginfiError::Unauthorized,
        close = fee_recipient
    )]
    pub borrow_order: AccountLoader<'info, BorrowOrder>,

    /// The rebalance order a reverse order was placed with, closed with it. Omitted for any other
    /// order.
    #[account(
        mut,
        address = borrow_order.load()?.rebalance_order
            @ MarginfiError::BorrowOrderRebalanceOrderMismatch,
        close = fee_recipient
    )]
    pub rebalance_order: Option<AccountLoader<'info, RebalanceOrder>>,

    /// CHECK: no checks whatsoever, the authority decides this without restriction
    #[account(mut)]
    pub fee_recipient: UncheckedAccount<'info>,
}

impl CloseBorrowOrder<'_> {
    /// Stop counting the order, and its rebalance order, on the account. Their `close` constraints
    /// close both when the instruction exits. Returns the event header and what the order filled.
    fn release(&self) -> MarginfiResult<(AccountEventHeader, u64)> {
        let mut account = self.marginfi_account.load_mut()?;
        check_order_close_state(&account)?;
        let order = self.borrow_order.load()?;
        check!(
            order.is_reverse() == self.rebalance_order.is_some(),
            MarginfiError::BorrowOrderRebalanceOrderMismatch
        );
        account.decrement_active_orders()?;
        let header = |account: &MarginfiAccount| {
            AccountEventHeader::new(
                Some(self.authority.key()),
                self.marginfi_account.key(),
                account,
            )
        };
        if let Some(rebalance_order) = self.rebalance_order.as_ref() {
            account.decrement_active_orders()?;
            emit!(MarginfiAccountCloseRebalanceOrderEvent {
                header: header(&account),
                rebalance_order: rebalance_order.key(),
            });
        }
        Ok((header(&account), order.filled))
    }
}

/// Shared by both `start` instructions.
#[derive(Accounts)]
pub struct StartBorrowOrderFill<'info> {
    #[account(constraint = !group.load()?.is_protocol_paused() @ MarginfiError::ProtocolPaused)]
    pub group: AccountLoader<'info, MarginfiGroup>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = !marginfi_account.load()?.get_flag(
            ORDER_BLOCKING_FLAGS | ACCOUNT_IN_ORDER_EXECUTION | ACCOUNT_IN_REBALANCE
                | ACCOUNT_IN_BORROW_ORDER
        ) @ MarginfiError::UnexpectedOrderExecutionState,
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    #[account(
        mut,
        has_one = marginfi_account @ MarginfiError::Unauthorized,
        has_one = bank @ MarginfiError::InvalidBankAccount
    )]
    pub borrow_order: AccountLoader<'info, BorrowOrder>,

    #[account(mut, has_one = group @ MarginfiError::InvalidGroup)]
    pub bank: AccountLoader<'info, Bank>,

    /// The bank whose deposit the fill changes: the destination an open deposits into or a close
    /// withdraws from, or the collateral a close sells. Omitted only for a wallet order's open.
    #[account(has_one = group @ MarginfiError::InvalidGroup)]
    pub asset_bank: Option<AccountLoader<'info, Bank>>,

    /// CHECK: the keeper; gains temporary leg authority for this transaction only.
    pub executor: UncheckedAccount<'info>,

    #[account(
        init,
        payer = fee_payer,
        space = 8 + BorrowOrderRecord::LEN,
        seeds = [BORROW_ORDER_RECORD_SEED.as_bytes(), borrow_order.key().as_ref()],
        bump,
    )]
    pub borrow_order_record: AccountLoader<'info, BorrowOrderRecord>,

    #[account(mut)]
    pub fee_payer: Signer<'info>,

    /// CHECK: validated by address.
    #[account(address = solana_instructions_sysvar::id())]
    pub instruction_sysvar: UncheckedAccount<'info>,

    pub system_program: Program<'info, System>,
}

/// Shared by both `end` instructions.
#[derive(Accounts)]
pub struct EndBorrowOrderFill<'info> {
    #[account(constraint = !group.load()?.is_protocol_paused() @ MarginfiError::ProtocolPaused)]
    pub group: AccountLoader<'info, MarginfiGroup>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = {
            let acc = marginfi_account.load()?;
            acc.get_flag(ACCOUNT_IN_BORROW_ORDER) && !acc.get_flag(ORDER_BLOCKING_FLAGS)
        } @ MarginfiError::UnexpectedOrderExecutionState,
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    #[account(
        mut,
        has_one = marginfi_account @ MarginfiError::Unauthorized,
        has_one = bank @ MarginfiError::InvalidBankAccount
    )]
    pub borrow_order: AccountLoader<'info, BorrowOrder>,

    #[account(has_one = group @ MarginfiError::InvalidGroup)]
    pub bank: AccountLoader<'info, Bank>,

    /// The bank `start` bound the fill to. Omitted only for a wallet order's open.
    #[account(has_one = group @ MarginfiError::InvalidGroup)]
    pub asset_bank: Option<AccountLoader<'info, Bank>>,

    #[account(mut)]
    pub executor: Signer<'info>,

    #[account(
        mut,
        constraint = borrow_order_record.load()?.order == borrow_order.key()
            @ MarginfiError::Unauthorized,
        has_one = executor @ MarginfiError::Unauthorized,
        close = executor
    )]
    pub borrow_order_record: AccountLoader<'info, BorrowOrderRecord>,

    /// The account's keeper-tip pool, shared with auto-rebalance.
    #[account(
        mut,
        seeds = [REBALANCE_FEE_POOL_SEED.as_bytes(), marginfi_account.key().as_ref()],
        bump,
    )]
    pub fee_pool: SystemAccount<'info>,

    pub system_program: Program<'info, System>,
    // The banks the fill prices, then the post-fill health observation set, follow in
    // remaining_accounts.
}

impl<'info> EndBorrowOrderFill<'info> {
    /// The record this `end` closes out, once the instruction is top-level and of `kind`.
    fn record_of(&self, kind: u8) -> MarginfiResult<Ref<'_, BorrowOrderRecord>> {
        validate_not_cpi_by_stack_height()?;
        let record = self.borrow_order_record.load()?;
        check_eq!(
            record.kind,
            kind,
            MarginfiError::BorrowOrderMalformedSandwich
        );
        Ok(record)
    }

    /// The asset bank this `end` was given, which must be the one its `start` bound.
    fn bound_asset_bank(
        &self,
        record: &BorrowOrderRecord,
    ) -> MarginfiResult<&AccountLoader<'info, Bank>> {
        let asset_bank = self
            .asset_bank
            .as_ref()
            .ok_or_else(|| error!(MarginfiError::BorrowOrderLegBankMismatch))?;
        check_eq!(
            asset_bank.key(),
            record.asset_bank,
            MarginfiError::BorrowOrderLegBankMismatch
        );
        Ok(asset_bank)
    }

    /// Pay the keeper the order's tip for a fill that moved `moved` of `total`, from the account's
    /// fee pool.
    fn pay_keeper_tip(&self, fee_pool_bump: u8, moved: u64, total: u64) -> MarginfiResult {
        let tip =
            self.borrow_order
                .load()?
                .tip_for(moved, total, fee_pool_spendable(&self.fee_pool)?);
        pay_from_fee_pool(
            &self.fee_pool,
            &self.executor.to_account_info(),
            &self.system_program,
            &self.marginfi_account.key(),
            fee_pool_bump,
            tip,
        )
    }
}
