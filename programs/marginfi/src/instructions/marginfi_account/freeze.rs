/// Admin-only instruction to toggle `ACCOUNT_FROZEN` on a marginfi account.
///
/// Behavior:
/// - When frozen, the account authority is blocked from major actions (borrow/deposit/withdraw/repay/transfer/etc.,
///   including updating/closing rebalance and borrow orders and withdrawing the rebalance fee
///   pool) with `AccountFrozen`.
/// - The slow governance admin retains access to operate the account while frozen (for
///   remediation/seizure); the fast group admin may only set the frozen flag. Rebalance orders,
///   borrow orders and the rebalance fee pool are authority-only, so they stay inaccessible until
///   unfrozen.
/// - Setting `frozen = false` requires the slow governance admin, clears the flag, and returns
///   control to the authority under normal auth rules.
pub fn set_account_freeze(ctx: Context<SetAccountFreeze>, frozen: bool) -> MarginfiResult {
    ix_utils::check_no_durable_nonce(&ctx.accounts.instruction_sysvar)?;
    let group = ctx.accounts.group.load()?;
    let required_authority = if frozen {
        group.admin
    } else {
        group.governance_admin
    };
    check_eq!(
        required_authority,
        ctx.accounts.admin.key(),
        MarginfiError::Unauthorized
    );
    let mut marginfi_account = ctx.accounts.marginfi_account.load_mut()?;
    if frozen {
        marginfi_account.set_flag(ACCOUNT_FROZEN, true);
    } else {
        marginfi_account.unset_flag(ACCOUNT_FROZEN, true);
    }
    marginfi_account.last_update = Clock::get()?.unix_timestamp as u64;

    emit!(MarginfiAccountFreezeEvent {
        header: AccountEventHeader {
            signer: Some(ctx.accounts.admin.key()),
            marginfi_account: ctx.accounts.marginfi_account.key(),
            marginfi_account_authority: marginfi_account.authority,
            marginfi_group: ctx.accounts.group.key(),
        },
        frozen,
    });

    Ok(())
}

use crate::{
    check_eq,
    events::{AccountEventHeader, MarginfiAccountFreezeEvent},
    ix_utils,
    prelude::*,
    state::marginfi_account::MarginfiAccountImpl,
};
use anchor_lang::prelude::*;
use marginfi_type_crate::types::{MarginfiAccount, MarginfiGroup, ACCOUNT_FROZEN};

#[derive(Accounts)]
pub struct SetAccountFreeze<'info> {
    pub group: AccountLoader<'info, MarginfiGroup>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    /// Fast admin when freezing; governance admin when unfreezing. The legacy account name is
    /// retained for instruction compatibility.
    pub admin: Signer<'info>,

    /// CHECK: instruction sysvar
    #[account(address = solana_instructions_sysvar::id())]
    pub instruction_sysvar: UncheckedAccount<'info>,
}
