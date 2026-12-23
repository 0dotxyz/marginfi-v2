use super::{check_order_close_state, load_marginfi_account_unless_closed};
use crate::events::{
    AccountEventHeader, KeeperCloseOrderEvent, MarginfiAccountCloseOrderEvent,
    MarginfiAccountExecuteOrderEvent, MarginfiAccountPlaceOrderEvent, SetKeeperCloseFlagsEvent,
};
use crate::instructions::marginfi_account::liquidate_start::validate_instructions;
use crate::ix_utils::{
    get_discrim_hash, keys_sha256_hash, validate_not_cpi_by_stack_height, Hashable,
};
use crate::math_error;
use crate::state::marginfi_account::{
    account_not_frozen_for_authority, commit_health_cache, get_health_components,
    get_tagged_account_health_components, is_signer_authorized, run_cb_price_gate, SpotTotals,
};
use crate::state::premium::{MarginfiAccountPremiumImpl, PremiumScratch};
use crate::{
    check,
    prelude::*,
    state::{
        marginfi_account::{LendingAccountImpl, MarginfiAccountImpl},
        marginfi_group::MarginfiGroupImpl,
        order::{ExecuteOrderRecordImpl, OrderImpl},
    },
};
use anchor_lang::prelude::*;
use bytemuck::Zeroable;
use fixed::types::I80F48;
use marginfi_type_crate::{
    constants::{
        ix_discriminators, EXECUTE_ORDER_SEED, FEE_STATE_SEED, ORDER_ACTIVE_TAGS, ORDER_SEED,
    },
    types::{
        BalanceSide, ExecuteOrderRecord, FeeState, HealthCache, HealthPriceMode, MarginfiAccount,
        MarginfiGroup, Order, OrderTrigger, OrderTriggerType, RequirementType, ACCOUNT_DISABLED,
        ACCOUNT_FROZEN, ACCOUNT_IN_DELEVERAGE, ACCOUNT_IN_FLASHLOAN, ACCOUNT_IN_ORDER_EXECUTION,
        ACCOUNT_IN_RECEIVERSHIP,
    },
};

pub fn place_order(
    ctx: Context<PlaceOrder>,
    bank_keys: Vec<Pubkey>,
    trigger: OrderTrigger,
) -> MarginfiResult {
    let PlaceOrder {
        marginfi_account: marginfi_account_loader,
        order: order_loader,
        fee_state: fee_state_loader,
        ..
    } = &ctx.accounts;

    let mut marginfi_account = marginfi_account_loader.load_mut()?;

    if Clock::get().unwrap().unix_timestamp > 0 {
        panic!("orders are temporarily paused until 1.13");
    }

    check!(
        bank_keys.len() == ORDER_ACTIVE_TAGS,
        MarginfiError::InvalidBalanceCount
    );

    // ORDER_ACTIVE_TAGS == 2
    let bank_key_1 = &bank_keys[0];
    let bank_key_2 = &bank_keys[1];

    check!(bank_key_1 != bank_key_2, MarginfiError::DuplicateBalance);

    let lending_account = &mut marginfi_account.lending_account;

    let balance_index_1 = lending_account.get_balance_index(bank_key_1)?;
    let balance_index_2 = lending_account.get_balance_index(bank_key_2)?;

    // Ensure we have one asset and one liability
    match (
        lending_account.balances[balance_index_1].get_side(),
        lending_account.balances[balance_index_2].get_side(),
    ) {
        (Some(BalanceSide::Assets), Some(BalanceSide::Liabilities)) => {}
        (Some(BalanceSide::Liabilities), Some(BalanceSide::Assets)) => {}
        _ => return err!(MarginfiError::InvalidAssetOrLiabilitiesCount),
    };

    // Reserve tags for the balances if necessary
    let balance_1_needs_tag = lending_account.balances[balance_index_1].tag == 0;
    let balance_2_needs_tag = lending_account.balances[balance_index_2].tag == 0;

    let empty_tag_count = balance_1_needs_tag as usize + balance_2_needs_tag as usize;

    if empty_tag_count > 0 {
        let new_tags = lending_account.reserve_n_tags(empty_tag_count);
        let mut tag_index = 0;

        if balance_1_needs_tag {
            lending_account.balances[balance_index_1].tag = new_tags[tag_index];
            tag_index += 1;
        }

        if balance_2_needs_tag {
            lending_account.balances[balance_index_2].tag = new_tags[tag_index];
        }
    }

    let tags = [
        lending_account.balances[balance_index_1].tag,
        lending_account.balances[balance_index_2].tag,
    ];

    let marginfi_account_key = marginfi_account_loader.key();

    let order_bump = ctx.bumps.order;

    let mut order = order_loader.load_init()?;

    order.initialize(
        marginfi_account_key,
        trigger,
        tags,
        order_bump,
        Clock::get()?.unix_timestamp,
    )?;
    marginfi_account.increment_active_orders()?;

    let fee_state = fee_state_loader.load()?;
    let order_init_flat_sol_fee = fee_state.order_init_flat_sol_fee;

    if order_init_flat_sol_fee > 0 {
        anchor_lang::system_program::transfer(
            ctx.accounts.transfer_flat_fee(),
            order_init_flat_sol_fee as u64,
        )?;
    }

    emit!(MarginfiAccountPlaceOrderEvent {
        header: AccountEventHeader {
            signer: Some(ctx.accounts.authority.key()),
            marginfi_account: marginfi_account_loader.key(),
            marginfi_account_authority: marginfi_account.authority,
            marginfi_group: marginfi_account.group,
        },
        order: order_loader.key(),
        trigger: order.trigger,
        stop_loss: order.stop_loss,
        take_profit: order.take_profit,
        tags,
    });

    Ok(())
}

pub fn close_order(ctx: Context<CloseOrder>) -> MarginfiResult {
    let CloseOrder {
        marginfi_account: marginfi_account_loader,
        authority,
        order: order_loader,
        ..
    } = &ctx.accounts;

    let mut marginfi_account = marginfi_account_loader.load_mut()?;
    check_order_close_state(&marginfi_account)?;
    marginfi_account.decrement_active_orders()?;

    emit!(MarginfiAccountCloseOrderEvent {
        header: AccountEventHeader {
            signer: Some(authority.key()),
            marginfi_account: marginfi_account_loader.key(),
            marginfi_account_authority: marginfi_account.authority,
            marginfi_group: marginfi_account.group,
        },
        order: order_loader.key(),
    });

    Ok(())
}

pub fn keeper_close_order(ctx: Context<KeeperCloseOrder>) -> MarginfiResult {
    let KeeperCloseOrder {
        order: order_loader,
        marginfi_account,
        ..
    } = &ctx.accounts;

    let order = order_loader.load()?;
    let marginfi_account_info = marginfi_account.to_account_info();

    let (authority_pk, group_pk, can_close) =
        match load_marginfi_account_unless_closed(&marginfi_account_info)? {
            None => (Pubkey::default(), Pubkey::default(), true),
            Some(mut marginfi_account) => {
                check_order_close_state(&marginfi_account)?;

                let balances = &marginfi_account.lending_account.balances;
                // Can close if the account is disabled (it can never execute the order) or any of
                // the balances used in the order no longer exists (or if its tag was cleared)
                let can_close = marginfi_account.get_flag(ACCOUNT_DISABLED)
                    || order.tags.iter().any(|tag| {
                        !balances
                            .iter()
                            .any(|balance| balance.is_active() && balance.tag == *tag)
                    });
                if can_close {
                    marginfi_account.decrement_active_orders()?;
                }
                (
                    marginfi_account.authority,
                    marginfi_account.group,
                    can_close,
                )
            }
        };

    check!(can_close, MarginfiError::LiquidatorOrderCloseNotAllowed);

    emit!(KeeperCloseOrderEvent {
        header: AccountEventHeader {
            signer: None,
            marginfi_account: marginfi_account_info.key(),
            marginfi_account_authority: authority_pk,
            marginfi_group: group_pk,
        },
        order: order_loader.key(),
    });

    Ok(())
}

pub fn set_keeper_close_flags(
    ctx: Context<SetKeeperCloseFlags>,
    bank_keys_opt: Option<Vec<Pubkey>>,
) -> MarginfiResult {
    let SetKeeperCloseFlags {
        marginfi_account, ..
    } = &ctx.accounts;

    let mut marginfi_account = marginfi_account.load_mut()?;

    let lending_account = &mut marginfi_account.lending_account;

    match bank_keys_opt {
        Some(ref keys) => {
            for bank_key in keys.iter() {
                let index = lending_account.get_balance_index(bank_key)?;

                let balance = &mut lending_account.balances[index];
                balance.tag = 0;
            }
        }
        None => {
            for balance in lending_account.balances.iter_mut() {
                balance.tag = 0;
            }
        }
    }

    emit!(SetKeeperCloseFlagsEvent {
        header: AccountEventHeader {
            signer: Some(ctx.accounts.authority.key()),
            marginfi_account: ctx.accounts.marginfi_account.key(),
            marginfi_account_authority: marginfi_account.authority,
            marginfi_group: marginfi_account.group,
        },
        bank_keys: bank_keys_opt,
    });

    Ok(())
}

pub fn start_execute_order<'info>(ctx: Context<'info, StartExecuteOrder<'info>>) -> MarginfiResult {
    let StartExecuteOrder {
        marginfi_account: marginfi_account_loader,
        fee_payer: _fee_payer,
        executor,
        order: order_loader,
        execute_record: execute_record_loader,
        instruction_sysvar,
        group,
        ..
    } = &ctx.accounts;

    let mut marginfi_account = marginfi_account_loader.load_mut()?;
    let mut order = order_loader.load_mut()?;
    let group_ref = group.load()?;

    if Clock::get().unwrap().unix_timestamp > 0 {
        panic!("orders are temporarily paused until 1.13");
    }

    marginfi_account.set_flag(ACCOUNT_IN_ORDER_EXECUTION, false);
    // Gate at start: the order can close a tagged balance before the end gate runs, so a bank
    // whose breaching price sets the trigger must be caught here while it's still active.
    run_cb_price_gate(&marginfi_account, &group_ref, ctx.remaining_accounts)?;

    let mut start_spot = SpotTotals::default();
    let (order_assets_in_equity, order_liabs_in_equity, order_asset_count, order_liab_count) =
        get_tagged_account_health_components(
            &marginfi_account,
            ctx.remaining_accounts,
            &order.tags,
            &mut Some(&mut start_spot),
        )?;
    // A spot value that left collateral unpriced cannot bound the executor at the end
    check!(
        !start_spot.incomplete,
        MarginfiError::OracleMaxConfidenceExceeded
    );

    check!(
        order_asset_count + order_liab_count == ORDER_ACTIVE_TAGS,
        MarginfiError::LendingAccountBalanceNotFound
    );
    // Prevents a footgun where a repaid liability is later deposited as an asset without clearing
    // the tag. For example, user opens order 1: A/B and 2: C/B, Order 1 fulfills A/B with repay_all
    // = false. Then later, user deposits B, which turns it into an asset. Keeper could, if the user
    // didn't first close C/B, fullfill C/B without repaying anything: this blocks that.
    check!(
        order_asset_count == 1 && order_liab_count == 1,
        MarginfiError::InvalidAssetOrLiabilitiesCount
    );

    let net = order_assets_in_equity
        .checked_sub(order_liabs_in_equity)
        .ok_or_else(math_error!())?;
    let net_spot = start_spot
        .assets
        .checked_sub(start_spot.liabilities)
        .ok_or_else(math_error!())?;

    // Check trigger condition
    match order.trigger {
        OrderTriggerType::StopLoss => {
            let sl: I80F48 = order.stop_loss.into();
            check!(net <= sl, MarginfiError::OrderTriggerNotMet);
            order.stop_loss = net.into();
        }
        OrderTriggerType::TakeProfit => {
            let tp: I80F48 = order.take_profit.into();
            check!(net >= tp, MarginfiError::OrderTriggerNotMet);
        }
        OrderTriggerType::Both => {
            let sl: I80F48 = order.stop_loss.into();
            let tp: I80F48 = order.take_profit.into();
            check!(net <= sl || net >= tp, MarginfiError::OrderTriggerNotMet);
            // This is only used if the stop loss was hit.
            order.stop_loss = net.into();
        }
    }

    // Create execution record
    let mut execute_record = execute_record_loader.load_init()?;

    // Store the order, executor, health of the order balances as well as all the active non-order balances.
    execute_record.initialize(
        order_loader.key(),
        executor.key(),
        &marginfi_account,
        &order.tags,
        &net,
        &net_spot,
    )?;

    validate_instructions(
        instruction_sysvar,
        ctx.program_id,
        &ix_discriminators::native::START_EXECUTE_ORDER,
        &ix_discriminators::native::END_EXECUTE_ORDER,
    )
}

pub fn end_execute_order<'info>(ctx: Context<'info, EndExecuteOrder<'info>>) -> MarginfiResult {
    let EndExecuteOrder {
        marginfi_account: marginfi_account_loader,
        order: order_loader,
        execute_record: execute_record_loader,
        fee_state: fee_state_loader,
        group,
        ..
    } = &ctx.accounts;

    validate_not_cpi_by_stack_height()?;
    let group_ref = group.load()?;

    if Clock::get().unwrap().unix_timestamp > 0 {
        panic!("orders are temporarily paused until 1.13");
    }

    let mut marginfi_account = marginfi_account_loader.load_mut()?;
    let order = order_loader.load()?;
    let execute_record = execute_record_loader.load()?;
    let fee_state = fee_state_loader.load()?;

    let mut health_cache = HealthCache::zeroed();
    let group = ctx.accounts.group.load()?;
    let mut premium_scratch = PremiumScratch::default();
    let mut end_spot = SpotTotals::default();
    let (
        (order_assets_in_equity, _order_liabs_in_equity, _order_asset_count, order_liab_count),
        is_healthy,
    ) = {
        let (assets, liabs) = get_health_components(
            &marginfi_account,
            &group,
            ctx.remaining_accounts,
            RequirementType::Maintenance,
            &mut Some(&mut health_cache),
            HealthPriceMode::Live { liq_cache: None },
            &mut Some(&mut premium_scratch),
        )?;

        let account_health = assets.checked_sub(liabs).ok_or_else(math_error!())?;

        let is_healthy = account_health >= I80F48::ZERO;

        health_cache.set_healthy(is_healthy);

        (
            get_tagged_account_health_components(
                &marginfi_account,
                ctx.remaining_accounts,
                &order.tags,
                &mut Some(&mut end_spot),
            )?,
            is_healthy,
        )
    };

    commit_health_cache(
        &mut marginfi_account,
        health_cache,
        Clock::get()?.unix_timestamp,
    )?;

    // Inline CB gate: order execution moves funds at oracle prices, so revert if any involved
    // bank's live price has jumped past the breach threshold relative to its reference.
    run_cb_price_gate(&marginfi_account, &group_ref, ctx.remaining_accounts)?;

    check!(
        order_liab_count.eq(&0), // All order liabilities should be closed
        MarginfiError::OrderLiabilityNotClosed
    );

    let net = order_assets_in_equity;

    // The user slippage constraint we want to enforce is:
    // net >= (1 - slippage) * (tp or sl)
    // where slippage is encoded as a u32 percent (0..100% mapped to 0..u32::MAX).

    // For the TP case another constraint(the max fee constraint) we want to enforce is:
    // net >= (1 - max_fee) * (start health)
    // It may be possible that the value (1 - max_fee) * (start health) is less than the
    // min allowed value based on the user's slippage constraint alone, in that case
    // we clamp it to the slippage, allowing for that much.
    // In the case where the value was greater we use (1 - max_fee) * (start health) instead.

    // Check that the liquidator did not over-withdraw.

    let slippage_frac = {
        let slippage = marginfi_type_crate::types::u32_to_centi(order.max_slippage);
        I80F48::ONE
            .checked_sub(slippage)
            .ok_or_else(math_error!())?
    };

    let max_fee_frac = {
        let max_fee: I80F48 = fee_state.order_execution_max_fee.into();
        I80F48::ONE.checked_sub(max_fee).ok_or_else(math_error!())?
    };

    let start_health: I80F48 = execute_record.order_start_health.into();

    // The share of the order's start value the executor may keep, as the EMA checks below allow
    // it: a stop loss's threshold was reset to the start value, so its slippage; a take profit's
    // floor is the higher of its slippage and fee floors.
    let slippage_share = I80F48::ONE
        .checked_sub(slippage_frac)
        .ok_or_else(math_error!())?;
    let take_profit_share = |floor: I80F48| -> MarginfiResult<I80F48> {
        // A take profit only triggers at a positive threshold, so its start value is positive
        if start_health <= I80F48::ZERO {
            return Ok(I80F48::ZERO);
        }
        let kept = floor.checked_div(start_health).ok_or_else(math_error!())?;
        Ok(I80F48::ONE.saturating_sub(kept).max(I80F48::ZERO))
    };

    let (triggered, executor_share) = match order.trigger {
        OrderTriggerType::StopLoss => {
            let sl: I80F48 = order.stop_loss.into();
            let allowed_sl = sl.checked_mul(slippage_frac).ok_or_else(math_error!())?;

            check!(
                net >= allowed_sl,
                MarginfiError::OrderExecutionOverWithdrawal
            );
            (OrderTriggerType::StopLoss, slippage_share)
        }
        OrderTriggerType::TakeProfit => {
            let tp: I80F48 = order.take_profit.into();
            let allowed_tp = tp.checked_mul(slippage_frac).ok_or_else(math_error!())?;

            let allowed_diff = start_health
                .checked_mul(max_fee_frac)
                .ok_or_else(math_error!())?;

            check!(
                net >= allowed_diff && net >= allowed_tp,
                MarginfiError::OrderExecutionOverWithdrawal
            );
            (
                OrderTriggerType::TakeProfit,
                take_profit_share(allowed_tp.max(allowed_diff))?,
            )
        }
        OrderTriggerType::Both => {
            let sl: I80F48 = order.stop_loss.into();
            let tp: I80F48 = order.take_profit.into();

            // This check relies on sl being < tp, which is enforced in the code to tell them apart
            if start_health >= tp {
                let allowed_tp = tp.checked_mul(slippage_frac).ok_or_else(math_error!())?;

                let allowed_diff = start_health
                    .checked_mul(max_fee_frac)
                    .ok_or_else(math_error!())?;

                check!(
                    net >= allowed_diff && net >= allowed_tp,
                    MarginfiError::OrderExecutionOverWithdrawal
                );
                (
                    OrderTriggerType::TakeProfit,
                    take_profit_share(allowed_tp.max(allowed_diff))?,
                )
            } else {
                let allowed_sl = sl.checked_mul(slippage_frac).ok_or_else(math_error!())?;

                check!(
                    net >= allowed_sl,
                    MarginfiError::OrderExecutionOverWithdrawal
                );
                (OrderTriggerType::StopLoss, slippage_share)
            }
        }
    };

    // The same share bounds what the executor keeps at spot prices. The executor trades at market,
    // near spot: where spot is on its side of the EMA, the EMA checks above undercount its take.
    // Start and end read the same Pyth prices (`validate_instructions` admits no oracle update in
    // between; a venue refresh can only accrue interest into its exchange rate), so the drop in the
    // order's spot value is what the executor withdrew less what it repaid, both at spot with their
    // confidence bands. Measured at plain prices the executor also keeps the band on what it trades,
    // by design (see guides/USER/ORDERS.md). An order already underwater at spot leaves the executor
    // nothing to keep.
    check!(
        !end_spot.incomplete,
        MarginfiError::OracleMaxConfidenceExceeded
    );
    let start_spot: I80F48 = execute_record.order_start_health_spot.into();
    let end_spot_net = end_spot
        .assets
        .checked_sub(end_spot.liabilities)
        .ok_or_else(math_error!())?;
    let executor_take_spot = start_spot
        .checked_sub(end_spot_net)
        .ok_or_else(math_error!())?;
    let allowed_take_spot = start_spot
        .max(I80F48::ZERO)
        .checked_mul(executor_share)
        .ok_or_else(math_error!())?;
    if executor_take_spot > allowed_take_spot {
        msg!(
            "executor keeps {:?} at spot, allowed {:?} ({:?} of {:?})",
            executor_take_spot.to_num::<f64>(),
            allowed_take_spot.to_num::<f64>(),
            executor_share.to_num::<f64>(),
            start_spot.to_num::<f64>()
        );
        return err!(MarginfiError::OrderExecutionOverWithdrawal);
    }

    // Only one asset and liab are currently involved in a balance, with the single liability being
    // closed.
    // * Note: There is a trivial edge case where e.g. a user has $50 A, $50 B, borrowing $50 C,
    // sets an order that would normally close A AND C but cannot execute because orders cannot
    // close two balances. See `limit_orders_overlap_ab_nearly_closes_a_ad_fails_start` for a demo.
    // We expect to eventually handle this once orders can support multiple positions (allowing the
    // keeper e.g. take $25 each from A/B and repay $50 C instead)
    let closed_order_balances_count = 1;

    // Check that the non-order balances remain unchanged, including inactive ones, and that the
    // whole account is maintenance-healthy (spot prices) after execution. The slippage checks above
    // are measured on the tagged pair in Equity (EMA) terms; they bound what the executor may take
    // from the user, but say nothing about whether the account is still solvent at spot. An order
    // that would leave the account unhealthy fails, even if it improved health, and the account is
    // left to liquidation.
    execute_record.check_health_and_verify_unchanged(
        &marginfi_account,
        closed_order_balances_count,
        is_healthy,
    )?;

    if is_healthy {
        marginfi_account.liquidation_tagged_at = 0;
    }

    // At this point we know that all non order balances were not touched and the order balances
    // that were touched:
    // 1) Is still above or equal to the trigger price (in equity terms), less slippage.
    // 2) Left the account maintenance-healthy overall.

    // Withdraw defers its snapshot refresh while ACCOUNT_IN_ORDER_EXECUTION is set, so this
    // handler owns it: claim at old rates and re-weight surviving liabilities against the
    // post-order collateral mix.
    marginfi_account.update_premium_snapshots(
        &group,
        &premium_scratch,
        Clock::get()?.unix_timestamp as u64,
        false,
    )?;

    marginfi_account.unset_flag(ACCOUNT_IN_ORDER_EXECUTION, false);
    marginfi_account.decrement_active_orders()?;

    // Execution closes the tagged liability balance and preserves all non-order balances,
    // leaving the tagged asset balance available for event metadata (even if only dust remains).
    let (asset_bank, asset_shares_after) = marginfi_account
        .lending_account
        .get_active_balances_iter()
        .find(|balance| balance.tag != 0 && order.tags.contains(&balance.tag))
        .map(|balance| (balance.bank_pk, balance.asset_shares))
        .unwrap_or_default();

    emit!(MarginfiAccountExecuteOrderEvent {
        header: AccountEventHeader {
            signer: Some(ctx.accounts.executor.key()),
            marginfi_account: marginfi_account_loader.key(),
            marginfi_account_authority: marginfi_account.authority,
            marginfi_group: marginfi_account.group,
        },
        order: order_loader.key(),
        created_at: order.created_at,
        max_slippage: order.max_slippage,
        asset_bank,
        asset_shares_after,
        triggered,
        equity_before_usd: execute_record.order_start_health,
        equity_after_usd: net.into(),
        closure_recipient: ctx.accounts.fee_recipient.key(),
        order_lamports_returned: order_loader.to_account_info().lamports(),
    });

    Ok(())
}

#[derive(Accounts)]
#[instruction(bank_keys: Vec<Pubkey>)]
pub struct PlaceOrder<'info> {
    #[account(
        constraint = (!group.load()?.is_protocol_paused()) @ MarginfiError::ProtocolPaused
    )]
    pub group: AccountLoader<'info, MarginfiGroup>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        has_one = authority @ MarginfiError::Unauthorized,
        constraint = {
            let acc = marginfi_account.load()?;
            !acc.get_flag(ACCOUNT_IN_ORDER_EXECUTION)
                && !acc.get_flag(ACCOUNT_IN_FLASHLOAN)
                && !acc.get_flag(ACCOUNT_FROZEN)
                && !acc.get_flag(ACCOUNT_DISABLED)
                && !acc.get_flag(ACCOUNT_IN_RECEIVERSHIP)
                && !acc.get_flag(ACCOUNT_IN_DELEVERAGE)
        } @MarginfiError::UnexpectedOrderExecutionState
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    #[account(mut)]
    pub fee_payer: Signer<'info>,

    pub authority: Signer<'info>,

    #[account(
        init,
        payer = fee_payer,
        space = 8 + std::mem::size_of::<Order>(),
        seeds = [
            ORDER_SEED.as_bytes(),
            marginfi_account.key().as_ref(),
            &keys_sha256_hash(&bank_keys) // This ensures each combination of balances has only one order.
        ],
        bump
    )]
    pub order: AccountLoader<'info, Order>,

    // Note: there is just one FeeState per program, so no further check is required.
    #[account(
        seeds = [FEE_STATE_SEED.as_bytes()],
        bump,
        has_one = global_fee_wallet @ MarginfiError::InvalidFeeWallet
    )]
    pub fee_state: AccountLoader<'info, FeeState>,

    /// CHECK: The fee admin's native SOL wallet, validated against fee state
    #[account(mut)]
    pub global_fee_wallet: UncheckedAccount<'info>,

    pub system_program: Program<'info, System>,
}

impl<'info> PlaceOrder<'info> {
    fn transfer_flat_fee(
        &self,
    ) -> CpiContext<'_, '_, '_, 'info, anchor_lang::system_program::Transfer<'info>> {
        CpiContext::new(
            self.system_program.key(),
            anchor_lang::system_program::Transfer {
                from: self.fee_payer.to_account_info(),
                to: self.global_fee_wallet.to_account_info(),
            },
        )
    }
}

#[derive(Accounts)]
pub struct CloseOrder<'info> {
    pub group: AccountLoader<'info, MarginfiGroup>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = {
            let a = marginfi_account.load()?;
            account_not_frozen_for_authority(&a, authority.key())
        } @ MarginfiError::AccountFrozen,
        constraint = {
            let a = marginfi_account.load()?;
            let g = group.load()?;
            is_signer_authorized(&a, g.governance_admin, authority.key(), false, false, false)
        } @ MarginfiError::Unauthorized
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    pub authority: Signer<'info>,

    #[account(
        mut,
        has_one = marginfi_account,
        close = fee_recipient
    )]
    pub order: AccountLoader<'info, Order>,

    /// CHECK: no checks whatsoever, marginfi account authority decides this without restriction
    #[account(mut)]
    pub fee_recipient: UncheckedAccount<'info>,

    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct KeeperCloseOrder<'info> {
    /// CHECK: This uses an unchecked account here so the instruction can be called even when the
    /// marginfi account was closed.
    /// The handler validates ownership and layout unless the account is already closed.
    #[account(mut)]
    pub marginfi_account: UncheckedAccount<'info>,

    /// CHECK: no checks whatsoever, keeper decides this without restriction
    #[account(mut)]
    pub fee_recipient: UncheckedAccount<'info>,

    #[account(
        mut,
        has_one = marginfi_account,
        close = fee_recipient
    )]
    pub order: AccountLoader<'info, Order>,
}

#[derive(Accounts)]
pub struct SetKeeperCloseFlags<'info> {
    pub group: AccountLoader<'info, MarginfiGroup>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = {
            let a = marginfi_account.load()?;
            account_not_frozen_for_authority(&a, authority.key())
        } @ MarginfiError::AccountFrozen,
        constraint = {
            let a = marginfi_account.load()?;
            let g = group.load()?;
            is_signer_authorized(&a, g.governance_admin, authority.key(), false, false, false)
        } @ MarginfiError::Unauthorized
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    pub authority: Signer<'info>,
}

#[derive(Accounts)]
pub struct StartExecuteOrder<'info> {
    #[account(
        constraint = (!group.load()?.is_protocol_paused()) @ MarginfiError::ProtocolPaused
    )]
    pub group: AccountLoader<'info, MarginfiGroup>,

    /// The account owning the order
    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = {
            let acc = marginfi_account.load()?;
            !acc.get_flag(ACCOUNT_IN_ORDER_EXECUTION)
                && !acc.get_flag(ACCOUNT_IN_FLASHLOAN)
                && !acc.get_flag(ACCOUNT_FROZEN)
                && !acc.get_flag(ACCOUNT_DISABLED)
                && !acc.get_flag(ACCOUNT_IN_RECEIVERSHIP)
                && !acc.get_flag(ACCOUNT_IN_DELEVERAGE)
        } @MarginfiError::UnexpectedOrderExecutionState
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    #[account(mut)]
    pub fee_payer: Signer<'info>,

    /// This account will have the authority to withdraw/repay as if they are the user authority
    /// until the end of the tx.
    ///
    /// CHECK: no checks whatsoever, executor decides this without restriction
    pub executor: UncheckedAccount<'info>,

    #[account(
        mut,
        has_one = marginfi_account
    )]
    pub order: AccountLoader<'info, Order>,

    /// This keeps track of the relevant state to be checked at the end of execution.
    #[account(
        init,
        payer = fee_payer,
        space = 8 + std::mem::size_of::<ExecuteOrderRecord>(),
        seeds = [
            EXECUTE_ORDER_SEED.as_bytes(),
            order.key().as_ref()
        ],
        bump
    )]
    pub execute_record: AccountLoader<'info, ExecuteOrderRecord>,

    /// CHECK: validated against known hard-coded sysvar key
    #[account(
        address = solana_instructions_sysvar::id()
    )]
    pub instruction_sysvar: UncheckedAccount<'info>,

    pub system_program: Program<'info, System>,
}

impl Hashable for StartExecuteOrder<'_> {
    fn get_hash() -> [u8; 8] {
        get_discrim_hash("global", "marginfi_account_start_execute_order")
    }
}

#[derive(Accounts)]
pub struct EndExecuteOrder<'info> {
    #[account(
        constraint = (!group.load()?.is_protocol_paused()) @ MarginfiError::ProtocolPaused
    )]
    pub group: AccountLoader<'info, MarginfiGroup>,

    /// The account owning the order
    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = {
            let acc = marginfi_account.load()?;
            acc.get_flag(ACCOUNT_IN_ORDER_EXECUTION)
                && !acc.get_flag(ACCOUNT_IN_FLASHLOAN)
                && !acc.get_flag(ACCOUNT_FROZEN)
                && !acc.get_flag(ACCOUNT_DISABLED)
                && !acc.get_flag(ACCOUNT_IN_RECEIVERSHIP)
                && !acc.get_flag(ACCOUNT_IN_DELEVERAGE)
        } @MarginfiError::UnexpectedOrderExecutionState
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    /// The executioner ☠️
    pub executor: Signer<'info>,

    /// CHECK: no checks whatsoever, executor decides this without restriction
    #[account(mut)]
    pub fee_recipient: UncheckedAccount<'info>,

    #[account(
        mut,
        has_one = marginfi_account,
        close = fee_recipient
    )]
    pub order: AccountLoader<'info, Order>,

    /// This keeps track of the relevant state to be checked at the end of execution.
    #[account(
        mut,
        has_one = order,
        has_one = executor,
        close = fee_recipient
    )]
    pub execute_record: AccountLoader<'info, ExecuteOrderRecord>,

    // Note: there is just one FeeState per program, so no further check is required.
    #[account(
        seeds = [FEE_STATE_SEED.as_bytes()],
        bump,
    )]
    pub fee_state: AccountLoader<'info, FeeState>,
}

impl Hashable for EndExecuteOrder<'_> {
    fn get_hash() -> [u8; 8] {
        get_discrim_hash("global", "marginfi_account_end_execute_order")
    }
}
