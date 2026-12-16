use crate::{check, MarginfiError, MarginfiResult};
use anchor_lang::prelude::*;
use marginfi_type_crate::{
    constants::FEE_STATE_SEED,
    types::{FeeState, LiquidationRecord, MarginfiAccount},
};

/// Close a liquidation record that its marginfi account no longer links to, and send its rent to
/// the global fee wallet.
///
/// Before `marginfi_account_close` required the record to be closed first, accounts could be
/// closed while their record stayed open. Such a record is orphaned:
/// `marginfi_account_close_liq_record` cannot close it (it needs the account to link back to the
/// record), and if the account is later re-created at the same address (e.g. a PDA account),
/// `marginfi_account_init_liq_record` fails because the record PDA is already in use, so the new
/// account cannot be liquidated via receivership.
///
/// This is permissionless. Rent always goes to the global fee wallet (like the permissionless
/// close of inactive accounts), not to `record_payer`.
///
/// The record is orphaned, and can be closed immediately, unless the `marginfi_account` address
/// holds a `MarginfiAccount` whose `liquidation_record` points to this record. That is the only
/// state in which a record is usable: liquidation and deleverage require the link. Every other
/// state is orphaned: the account was closed, re-created without a link (it cannot link one, since
/// the PDA is taken), or the address now holds some other account.
pub fn close_orphan_liquidation_record(
    ctx: Context<CloseOrphanLiquidationRecord>,
) -> MarginfiResult {
    let record_key = ctx.accounts.liquidation_record.key();
    let account_info = ctx.accounts.marginfi_account.to_account_info();
    check!(
        !links_to_record(&account_info, record_key)?,
        MarginfiError::IllegalAction,
        "Account still links to this record, use marginfi_account_close_liq_record"
    );

    Ok(())
}

/// True only if `account_info` holds a `MarginfiAccount` whose `liquidation_record` is
/// `record_key`. Fails if it claims to be a `MarginfiAccount` but cannot be read.
fn links_to_record(account_info: &AccountInfo, record_key: Pubkey) -> Result<bool> {
    if account_info.owner != &crate::ID {
        return Ok(false);
    }
    let data = account_info.try_borrow_data()?;
    let Some(body) = data.strip_prefix(&MarginfiAccount::DISCRIMINATOR) else {
        return Ok(false);
    };

    let marginfi_account: &MarginfiAccount = body
        .get(..std::mem::size_of::<MarginfiAccount>())
        .and_then(|bytes| bytemuck::try_from_bytes(bytes).ok())
        .ok_or_else(|| error!(ErrorCode::AccountDidNotDeserialize))?;
    Ok(marginfi_account.liquidation_record == record_key)
}

#[derive(Accounts)]
pub struct CloseOrphanLiquidationRecord<'info> {
    /// CHECK: The account the record tracks, validated by the record's `marginfi_account` field.
    /// May be closed, a re-created `MarginfiAccount`, or any other account.
    pub marginfi_account: UncheckedAccount<'info>,

    #[account(
        mut,
        close = global_fee_wallet,
        has_one = marginfi_account @ MarginfiError::InvalidLiquidationRecord,
    )]
    pub liquidation_record: AccountLoader<'info, LiquidationRecord>,

    // Note: there is just one FeeState per program, so no further check is required.
    #[account(
        seeds = [FEE_STATE_SEED.as_bytes()],
        bump,
        has_one = global_fee_wallet @ MarginfiError::InvalidFeeWallet
    )]
    pub fee_state: AccountLoader<'info, FeeState>,

    /// CHECK: The fee admin's native SOL wallet, validated against fee state. Receives the rent.
    #[account(mut)]
    pub global_fee_wallet: UncheckedAccount<'info>,
}
