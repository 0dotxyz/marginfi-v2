// Note: Although flash loans are not explicitly disabled during a protocol pause, they are disabled
// in effect because withdraw/borrow/deposit/repay are all disabled.
use crate::{
    check,
    ix_utils::{
        get_discrim_hash, validate_not_cpi_by_stack_height, validate_not_cpi_with_sysvar, Hashable,
    },
    prelude::*,
    state::marginfi_account::{
        check_account_init_health_and_clear_tag, commit_health_cache,
        run_cb_price_gate_skip_zero_weight, LendingAccountImpl, MarginfiAccountImpl,
        SpotEmaSpreadCheck,
    },
    state::premium::{MarginfiAccountPremiumImpl, PremiumScratch},
};
use anchor_lang::prelude::*;
use bytemuck::Zeroable;
use marginfi_type_crate::{
    constants::ix_discriminators::native::END_FLASHLOAN,
    types::{
        HealthCache, MarginfiAccount, MarginfiGroup, ACCOUNT_DISABLED, ACCOUNT_FROZEN,
        ACCOUNT_IN_DELEVERAGE, ACCOUNT_IN_FLASHLOAN, ACCOUNT_IN_ORDER_EXECUTION,
        ACCOUNT_IN_RECEIVERSHIP,
    },
};
use solana_instructions_sysvar::load_instruction_at_checked;

pub fn lending_account_start_flashloan(
    ctx: Context<LendingAccountStartFlashloan>,
    end_index: u64,
) -> MarginfiResult<()> {
    check_flashloan_can_start(
        &ctx.accounts.marginfi_account,
        &ctx.accounts.ixs_sysvar,
        end_index as usize,
    )?;

    let mut marginfi_account = ctx.accounts.marginfi_account.load_mut()?;
    marginfi_account.set_flag(ACCOUNT_IN_FLASHLOAN, false);

    Ok(())
}

#[derive(Accounts)]
pub struct LendingAccountStartFlashloan<'info> {
    #[account(
        mut,
        has_one = authority @ MarginfiError::Unauthorized,
        constraint = {
            let acc = marginfi_account.load()?;
            !acc.get_flag(ACCOUNT_IN_FLASHLOAN)
                && !acc.get_flag(ACCOUNT_IN_DELEVERAGE)
                && !acc.get_flag(ACCOUNT_IN_RECEIVERSHIP)
                && !acc.get_flag(ACCOUNT_DISABLED)
                && !acc.get_flag(ACCOUNT_FROZEN)
                && !acc.get_flag(ACCOUNT_IN_ORDER_EXECUTION)
        } @MarginfiError::IllegalFlashloan
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    pub authority: Signer<'info>,

    /// CHECK: Instructions sysvar
    #[account(address = solana_instructions_sysvar::ID)]
    pub ixs_sysvar: UncheckedAccount<'info>,
}

const END_FL_IX_MARGINFI_ACCOUNT_AI_IDX: usize = 0;
impl Hashable for LendingAccountStartFlashloan<'_> {
    fn get_hash() -> [u8; 8] {
        get_discrim_hash("global", "lending_account_start_flashloan")
    }
}

/// Checklist
/// 1. `end_flashloan` ix index is after `start_flashloan` ix index
/// 2. Ixs has an `end_flashloan` ix present
/// 3. `end_flashloan` ix is for the marginfi program
/// 4. `end_flashloan` ix is for the same marginfi account
/// 5. Start flashloan ix is not in CPI
/// 6. End flashloan ix is not in CPI
pub fn check_flashloan_can_start(
    marginfi_account: &AccountLoader<MarginfiAccount>,
    sysvar_ixs: &AccountInfo,
    end_fl_idx: usize,
) -> MarginfiResult<()> {
    let current_ix_idx: usize = validate_not_cpi_with_sysvar(sysvar_ixs)?;
    check!(current_ix_idx < end_fl_idx, MarginfiError::IllegalFlashloan);
    validate_not_cpi_by_stack_height()?;

    // Will error if ix doesn't exist
    let unchecked_end_fl_ix = load_instruction_at_checked(end_fl_idx, sysvar_ixs)?;

    let discrim = unchecked_end_fl_ix
        .data
        .get(..END_FLASHLOAN.len())
        .ok_or(MarginfiError::IllegalFlashloan)?;
    if discrim != END_FLASHLOAN {
        msg!("discrim: {:?}, expected: {:?}", discrim, END_FLASHLOAN);
        return err!(MarginfiError::IllegalFlashloan);
    }

    check!(
        unchecked_end_fl_ix.program_id.eq(&crate::ID),
        MarginfiError::IllegalFlashloan
    );

    let end_fl_ix = unchecked_end_fl_ix;

    let end_fl_marginfi_account = end_fl_ix
        .accounts
        .get(END_FL_IX_MARGINFI_ACCOUNT_AI_IDX)
        .ok_or(MarginfiError::IllegalFlashloan)?;

    check!(
        end_fl_marginfi_account.pubkey.eq(&marginfi_account.key()),
        MarginfiError::IllegalFlashloan
    );

    Ok(())
}

pub fn lending_account_end_flashloan<'info>(
    ctx: Context<'info, LendingAccountEndFlashloan<'info>>,
) -> MarginfiResult<()> {
    validate_not_cpi_by_stack_height()?;

    let mut marginfi_account = ctx.accounts.marginfi_account.load_mut()?;

    marginfi_account.unset_flag(ACCOUNT_IN_FLASHLOAN, false);

    let group = ctx.accounts.group.load()?;
    let mut health_cache = HealthCache::zeroed();
    let mut premium_scratch = PremiumScratch::default();
    check_account_init_health_and_clear_tag(
        &mut marginfi_account,
        &group,
        ctx.remaining_accounts,
        &mut Some(&mut health_cache),
        &mut Some(&mut premium_scratch),
        SpotEmaSpreadCheck::EnforceWeights,
    )?;

    // Enforce borrow's deferred gate: revert if new premium debt can't be priced here.
    check!(
        !premium_scratch.refresh_unavailable(),
        MarginfiError::PremiumSnapshotUnavailable
    );

    // Claim premium at the old rates and refresh every liability's premium rate snapshot with
    // the post-flashloan balances. Ratchet on incomplete is unreachable today (the gate above
    // reverts first) — `true` is defense-in-depth so this owner-signed path can never regress
    // to a rate freeze if that gate is ever relaxed.
    marginfi_account.update_premium_snapshots(
        &group,
        &premium_scratch,
        Clock::get()?.unix_timestamp as u64,
        true,
    )?;

    if marginfi_account.lending_account.has_liabilities() {
        run_cb_price_gate_skip_zero_weight(&marginfi_account, &group, ctx.remaining_accounts)?;
    }

    // The flashloan flag was cleared above, so this writes the cache for the final balances.
    commit_health_cache(
        &mut marginfi_account,
        health_cache,
        Clock::get()?.unix_timestamp,
    )?;

    Ok(())
}

#[derive(Accounts)]
pub struct LendingAccountEndFlashloan<'info> {
    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        has_one = authority @ MarginfiError::Unauthorized,
        constraint = {
            let acc = marginfi_account.load()?;
            acc.get_flag(ACCOUNT_IN_FLASHLOAN)
                && !acc.get_flag(ACCOUNT_IN_DELEVERAGE)
                && !acc.get_flag(ACCOUNT_IN_RECEIVERSHIP)
                && !acc.get_flag(ACCOUNT_DISABLED)
                && !acc.get_flag(ACCOUNT_FROZEN)
                && !acc.get_flag(ACCOUNT_IN_ORDER_EXECUTION)
        } @MarginfiError::IllegalFlashloan
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    /// Needed for the same-asset emode checks and the premium snapshot recompute; validated by
    /// the `has_one = group` on `marginfi_account`.
    pub group: AccountLoader<'info, MarginfiGroup>,

    pub authority: Signer<'info>,
}

impl Hashable for LendingAccountEndFlashloan<'_> {
    fn get_hash() -> [u8; 8] {
        get_discrim_hash("global", "lending_account_end_flashloan")
    }
}
