use crate::ix_utils;
use crate::{
    check,
    constants::{LIQUIDATION_BONUS_FEE_MINIMUM, LIQUIDATION_CLOSEOUT_DOLLAR_THRESHOLD},
    events::{DeleverageEvent, LiquidationReceiverEvent},
    ix_utils::{get_discrim_hash, validate_not_cpi_by_stack_height, Hashable},
    prelude::*,
    state::{
        liquidation_record::{
            equity_capped_premium, premium_fits_equity, tag_adjusted_premium, tag_after_liquidation,
        },
        marginfi_account::{
            check_pre_liquidation_condition_and_get_account_health,
            clear_liquidation_price_cache_locks, finalize_health_cache, get_health_components,
            LendingAccountImpl, MarginfiAccountImpl,
        },
        premium::{MarginfiAccountPremiumImpl, PremiumScratch},
    },
    utils::i80f48_to_f64,
};
use anchor_lang::prelude::*;
use bytemuck::Zeroable;
use fixed::types::I80F48;
use fixed_macro::types::I80F48;
use marginfi_type_crate::{
    constants::FEE_STATE_SEED,
    types::{
        CollateralEquity, FeeState, HealthCache, HealthPriceMode, LiquidationRecord,
        MarginfiAccount, MarginfiGroup, ReceivershipCacheOrigin, RequirementType, ACCOUNT_DISABLED,
        ACCOUNT_IN_DELEVERAGE, ACCOUNT_IN_FLASHLOAN, ACCOUNT_IN_ORDER_EXECUTION,
        ACCOUNT_IN_RECEIVERSHIP,
    },
};

fn validate_receivership_cache(
    account: &MarginfiAccount,
    origin: ReceivershipCacheOrigin,
) -> MarginfiResult {
    check!(
        account.health_cache.has_receivership_origin(origin),
        MarginfiError::UnexpectedLiquidationState,
        "Health cache was replaced after receivership started"
    );
    Ok(())
}

/// (Permissionless) Ends a liquidation. Records the liquidation event in the user's record. Debits a
/// small flat sol fee to the global fee wallet.
/// * Fails if the account lost more health than the value the liquidator took out of it
/// * Fails if it leaves debt that the collateral left does not cover, at the EMA or at the spot
///   price
/// * Fails if liquidator earned too much profit (took more assets in exchange for repayment of
///   liabs that they were allowed). A tag grows that allowance over time, except on emode-boosted
///   collateral, which holds it at the configured base.
/// * While the account keeps any debt, that allowance is also capped at the account's equity as a
///   share of its debt, at the EMA or the spot price, whichever is lower. That equity counts only
///   collateral with maintenance weight at the start.
pub fn end_liquidation<'info>(ctx: Context<'info, EndLiquidation<'info>>) -> MarginfiResult {
    let mut marginfi_account = ctx.accounts.marginfi_account.load_mut()?;
    let mut liq_record = ctx.accounts.liquidation_record.load_mut()?;
    let fee_state = ctx.accounts.fee_state.load()?;
    let group = ctx.accounts.group.load()?;

    validate_not_cpi_by_stack_height()?;

    validate_receivership_cache(&marginfi_account, ReceivershipCacheOrigin::Liquidation)?;

    let pre_assets_equity: I80F48 = liq_record.cache.asset_value_equity.into();

    // Below the threshold the account may end healthy or fully cleared; the premium cap still
    // applies.
    let below_closeout_threshold = pre_assets_equity < LIQUIDATION_CLOSEOUT_DOLLAR_THRESHOLD;
    let pre_liabs_equity: I80F48 = liq_record.cache.liability_value_equity.into();

    // Read before `end_receivership` updates them. The cache provenance check above guarantees
    // the e-mode bit still comes from the start; receivership legs suspend the tag clear.
    let tagged_at = marginfi_account.liquidation_tagged_at;
    let emode_boosted = marginfi_account.health_cache.is_emode_boosted();

    let fee_state_max_fee: I80F48 = fee_state.liquidation_max_fee.into();
    let base_premium = I80F48::max(fee_state_max_fee, LIQUIDATION_BONUS_FEE_MINIMUM);
    let premium = if emode_boosted {
        base_premium
    } else {
        tag_adjusted_premium(base_premium, tagged_at, Clock::get()?.unix_timestamp)
    };
    let pre_collateral_equity: I80F48 = liq_record.cache.collateral_value_equity.into();
    let pre_collateral_equity_rt: I80F48 = liq_record.cache.collateral_value_equity_rt.into();
    let pre_liabs_equity_rt: I80F48 = liq_record.cache.liability_value_equity_rt.into();
    // When the premium does not fit the equity, the account may end healthy as well: a liquidation
    // that repays all of its debt can leave collateral behind.
    let premium_fits = premium_fits_equity(pre_collateral_equity, pre_liabs_equity, premium)
        && premium_fits_equity(pre_collateral_equity_rt, pre_liabs_equity_rt, premium);

    let (seized, seized_f64, repaid, repaid_f64) = end_receivership(
        &mut marginfi_account,
        &group,
        &mut liq_record,
        ctx.remaining_accounts,
        below_closeout_threshold || !premium_fits,
        true,
    )?;

    // The equity share caps the premium only while debt is left. A liquidation that repays all of
    // the debt is held to the premium alone.
    let premium = if premium_fits || !marginfi_account.lending_account.has_liabilities() {
        premium
    } else {
        let premium = equity_capped_premium(premium, pre_collateral_equity, pre_liabs_equity);
        equity_capped_premium(premium, pre_collateral_equity_rt, pre_liabs_equity_rt)
    };
    let max_fee: I80F48 = I80F48!(1) + premium;

    // Ensure seized asset‐value ≤ N% of repaid liability‐value, where N = 100% + the bonus fee
    check!(
        seized <= repaid * max_fee,
        MarginfiError::LiquidationPremiumTooHigh
    );

    let liquidation_flat_sol_fee = fee_state.liquidation_flat_sol_fee;
    if liquidation_flat_sol_fee > 0 {
        anchor_lang::system_program::transfer(
            ctx.accounts.transfer_flat_fee(),
            liquidation_flat_sol_fee as u64,
        )?;
    }

    emit!(LiquidationReceiverEvent {
        marginfi_account: ctx.accounts.marginfi_account.key(),
        liquidation_receiver: ctx.accounts.liquidation_receiver.key(),
        liquidatee_assets_seized: seized_f64,
        liquidatee_liability_repaid: repaid_f64,
        lamps_fee_paid: liquidation_flat_sol_fee
    });

    Ok(())
}

/// (Permissioned) Ends a deleverage. Records the liquidation event in the user's record.
/// * Fails if account is less healthy than it was at start. No premium is taken, so there is no
///   extracted value to fund a health loss.
///   Note: no fees taken.
pub fn end_deleverage<'info>(ctx: Context<'info, EndDeleverage<'info>>) -> MarginfiResult {
    ix_utils::check_no_durable_nonce(&ctx.accounts.instruction_sysvar)?;
    let mut marginfi_account = ctx.accounts.marginfi_account.load_mut()?;
    let mut liq_record = ctx.accounts.liquidation_record.load_mut()?;
    let group = ctx.accounts.group.load()?;

    validate_not_cpi_by_stack_height()?;

    validate_receivership_cache(&marginfi_account, ReceivershipCacheOrigin::Deleverage)?;

    marginfi_account.unset_flag(ACCOUNT_IN_DELEVERAGE, false);
    let (_, seized_f64, _, repaid_f64) = end_receivership(
        &mut marginfi_account,
        &group,
        &mut liq_record,
        ctx.remaining_accounts,
        true,
        false,
    )?;

    emit!(DeleverageEvent {
        marginfi_account: ctx.accounts.marginfi_account.key(),
        risk_admin: ctx.accounts.risk_admin.key(),
        deleveragee_assets_seized: seized_f64,
        deleveragee_liability_repaid: repaid_f64,
    });

    Ok(())
}

// Common logic for both liquidation and deleverage.
// * `may_end_healthy`: the account may end healthy. Deleverage always allows it.
// * `premium_capped`: the caller enforces a premium cap on what the receiver seized, so health may
//   fall by up to that premium. Deleverage takes no premium and must not worsen health at all.
pub fn end_receivership<'info>(
    marginfi_account: &mut MarginfiAccount,
    group: &MarginfiGroup,
    liq_record: &mut LiquidationRecord,
    remaining_ais: &'info [AccountInfo<'info>],
    may_end_healthy: bool,
    premium_capped: bool,
) -> Result<(I80F48, f64, I80F48, f64)> {
    let pre_assets: I80F48 = liq_record.cache.asset_value_maint.into();
    let pre_liabs: I80F48 = liq_record.cache.liability_value_maint.into();
    let pre_assets_equity: I80F48 = liq_record.cache.asset_value_equity.into();
    let pre_liabs_equity: I80F48 = liq_record.cache.liability_value_equity.into();
    let pre_health: I80F48 = pre_assets - pre_liabs;

    let clock = Clock::get()?;
    let mut post_hc = HealthCache::zeroed();
    let (post_health, _post_assets, _post_liabs) =
        check_pre_liquidation_condition_and_get_account_health(
            marginfi_account,
            group,
            remaining_ais,
            None,
            &mut Some(&mut post_hc),
            HealthPriceMode::Cached {
                collateral_equity: None,
            },
            may_end_healthy,
        )?;
    // A liquidation that leaves debt must leave it covered, so the Equity pass totals what is left
    let leaves_debt = premium_capped && marginfi_account.lending_account.has_liabilities();
    let mut equity_left = CollateralEquity::default();
    let mut premium_scratch = PremiumScratch::default();
    let (post_assets_equity, post_liabilities_equity) = get_health_components(
        marginfi_account,
        group,
        remaining_ais,
        RequirementType::Equity,
        &mut Some(&mut post_hc),
        HealthPriceMode::Cached {
            collateral_equity: leaves_debt.then_some(&mut equity_left),
        },
        &mut Some(&mut premium_scratch),
    )?;

    clear_liquidation_price_cache_locks(marginfi_account, remaining_ais)?;
    // Maintenance and equity only; the `*_COMPUTED` flags tell readers which values are present.
    // Written while the account is still in receivership, so it bypasses `commit_health_cache`.
    finalize_health_cache(&mut post_hc, clock.unix_timestamp)?;
    marginfi_account.set_health_cache(post_hc);

    // Claim premium at the old rates and refresh every liability's premium rate snapshot with
    // the post-liquidation collateral mix (cached prices).
    marginfi_account.update_premium_snapshots(
        group,
        &premium_scratch,
        clock.unix_timestamp as u64,
        false,
    )?;

    let seized: I80F48 = pre_assets_equity - post_assets_equity;
    let repaid: I80F48 = pre_liabs_equity - post_liabilities_equity;

    if premium_capped {
        // The receivership may cost the account at most the value the receiver took out of it,
        // which the premium cap bounds.
        let extracted: I80F48 = I80F48::max(I80F48::ZERO, seized - repaid);
        if pre_health - post_health > extracted {
            msg!(
                "health fell by more than the {} extracted: {} -> {}",
                extracted,
                pre_health,
                post_health
            );
            return err!(MarginfiError::WorseHealthPostLiquidation);
        }

        if leaves_debt
            && (equity_left.collateral_value_equity < post_liabilities_equity
                || equity_left.collateral_value_equity_rt < equity_left.liability_value_equity_rt)
        {
            msg!(
                "collateral left does not cover the debt left: {} < {} at the EMA or {} < {} at spot",
                i80f48_to_f64(equity_left.collateral_value_equity),
                i80f48_to_f64(post_liabilities_equity),
                i80f48_to_f64(equity_left.collateral_value_equity_rt),
                i80f48_to_f64(equity_left.liability_value_equity_rt)
            );
            return err!(MarginfiError::WorseHealthPostLiquidation);
        }
    } else if pre_health > post_health {
        msg!(
            "pre_health > post_health: {} >= {}",
            pre_health,
            post_health
        );
        return err!(MarginfiError::WorseHealthPostLiquidation);
    }

    let now = clock.unix_timestamp;

    // clear receivership
    for balance in &mut marginfi_account.lending_account.balances {
        balance.set_receivership_collateral(false);
    }
    marginfi_account.unset_flag(ACCOUNT_IN_RECEIVERSHIP, false);
    liq_record.liquidation_receiver = Pubkey::default();
    marginfi_account.liquidation_tagged_at = tag_after_liquidation(
        marginfi_account.liquidation_tagged_at,
        pre_health,
        post_health,
        pre_liabs_equity,
        repaid,
        now,
    );

    let seized_f64 = seized.to_num::<f64>();
    let repaid_f64 = repaid.to_num::<f64>();
    // record the entry in the liquidation record
    {
        // Rotate left to eject the oldest entry
        liq_record.entries.rotate_left(1);
        let entry = &mut liq_record.entries[3];

        entry.asset_amount_seized = seized_f64.to_le_bytes();
        entry.liab_amount_repaid = repaid_f64.to_le_bytes();
        entry.timestamp = now;
    }

    Ok((
        seized,
        seized.to_num::<f64>(),
        repaid,
        repaid.to_num::<f64>(),
    ))
}

#[derive(Accounts)]
pub struct EndLiquidation<'info> {
    // Note: Must be the first account for tx introspection, do not move.
    /// Account under liquidation
    #[account(
        mut,
        has_one = liquidation_record @ MarginfiError::InvalidLiquidationRecord,
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = {
            let acc = marginfi_account.load()?;
            acc.get_flag(ACCOUNT_IN_RECEIVERSHIP)
                && !acc.get_flag(ACCOUNT_IN_DELEVERAGE)
                && !acc.get_flag(ACCOUNT_IN_FLASHLOAN)
                && !acc.get_flag(ACCOUNT_DISABLED)
                && !acc.get_flag(ACCOUNT_IN_ORDER_EXECUTION)
        } @MarginfiError::UnexpectedLiquidationState
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    /// The associated liquidation record PDA for the given `marginfi_account`
    #[account(
        mut,
        has_one = liquidation_receiver @ MarginfiError::InvalidLiquidationReceiver
    )]
    pub liquidation_record: AccountLoader<'info, LiquidationRecord>,

    pub group: AccountLoader<'info, MarginfiGroup>,

    // Note: mutable signer because it must pay the transfer fee
    #[account(mut)]
    pub liquidation_receiver: Signer<'info>,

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

    /// Optional separate payer for the flat liquidation fee. When provided it must sign and pays the
    /// fee; when omitted, the `liquidation_receiver` pays (the default).
    #[account(mut)]
    pub fee_payer: Option<Signer<'info>>,
}

impl<'info> EndLiquidation<'info> {
    fn transfer_flat_fee(
        &self,
    ) -> CpiContext<'_, '_, '_, 'info, anchor_lang::system_program::Transfer<'info>> {
        // The flat fee is paid by `fee_payer` when supplied, otherwise by the liquidation receiver.
        let from = match &self.fee_payer {
            Some(fee_payer) => fee_payer.to_account_info(),
            None => self.liquidation_receiver.to_account_info(),
        };
        CpiContext::new(
            self.system_program.key(),
            anchor_lang::system_program::Transfer {
                from,
                to: self.global_fee_wallet.to_account_info(),
            },
        )
    }
}

impl Hashable for EndLiquidation<'_> {
    fn get_hash() -> [u8; 8] {
        get_discrim_hash("global", "end_liquidation")
    }
}

// Note: risk admin only
#[derive(Accounts)]
pub struct EndDeleverage<'info> {
    #[account(
        mut,
        has_one = liquidation_record,
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = {
            let acc = marginfi_account.load()?;
            acc.get_flag(ACCOUNT_IN_RECEIVERSHIP)
                && acc.get_flag(ACCOUNT_IN_DELEVERAGE)
                && !acc.get_flag(ACCOUNT_IN_FLASHLOAN)
                && !acc.get_flag(ACCOUNT_DISABLED)
                && !acc.get_flag(ACCOUNT_IN_ORDER_EXECUTION)
        } @MarginfiError::UnexpectedLiquidationState
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    #[account(
        mut,
        constraint = {
            let req = liquidation_record.load()?;
            req.liquidation_receiver == risk_admin.key()
        } @MarginfiError::Unauthorized
    )]
    pub liquidation_record: AccountLoader<'info, LiquidationRecord>,

    #[account(
        has_one = risk_admin,
    )]
    pub group: AccountLoader<'info, MarginfiGroup>,

    pub risk_admin: Signer<'info>,

    /// CHECK: instruction sysvar
    #[account(address = solana_instructions_sysvar::id())]
    pub instruction_sysvar: UncheckedAccount<'info>,
}

impl Hashable for EndDeleverage<'_> {
    fn get_hash() -> [u8; 8] {
        get_discrim_hash("global", "end_deleverage")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use marginfi_type_crate::types::{DELEVERAGE_START, LIQUIDATION_START};

    #[test]
    fn receivership_start_cache_requires_matching_origin() {
        let mut account = MarginfiAccount::zeroed();
        let mut cache = HealthCache::zeroed();
        cache.set_emode_boosted(true);

        for origin in [
            ReceivershipCacheOrigin::Liquidation,
            ReceivershipCacheOrigin::Deleverage,
        ] {
            let other = match origin {
                ReceivershipCacheOrigin::Liquidation => ReceivershipCacheOrigin::Deleverage,
                ReceivershipCacheOrigin::Deleverage => ReceivershipCacheOrigin::Liquidation,
            };
            account.set_receivership_start_health_cache(cache, origin);
            assert!(account.health_cache.is_emode_boosted());
            assert!(validate_receivership_cache(&account, origin).is_ok());
            assert!(validate_receivership_cache(&account, other).is_err());

            // Even a copy of the stamped cache loses provenance on an ordinary write.
            account.set_health_cache(account.health_cache);
            assert!(account.health_cache.is_emode_boosted());
            assert!(validate_receivership_cache(&account, origin).is_err());

            // A failed pulse can replace an e-mode cache with a fresh zeroed one.
            account.set_receivership_start_health_cache(cache, origin);
            account.set_health_cache(HealthCache::zeroed());
            assert!(!account.health_cache.is_emode_boosted());
            assert!(validate_receivership_cache(&account, origin).is_err());
        }

        account.health_cache.flags |= LIQUIDATION_START | DELEVERAGE_START;
        assert!(
            validate_receivership_cache(&account, ReceivershipCacheOrigin::Liquidation).is_err()
        );
        assert!(
            validate_receivership_cache(&account, ReceivershipCacheOrigin::Deleverage).is_err()
        );
    }
}
