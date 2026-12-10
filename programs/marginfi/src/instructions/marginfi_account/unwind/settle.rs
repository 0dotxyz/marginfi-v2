use anchor_lang::solana_program::program::invoke_signed;
use anchor_lang::{prelude::*, AccountsClose};
use anchor_spl::token::{self, SyncNative, Token, TokenAccount};
use fixed::types::I80F48;
use solana_stake_interface::{
    instruction as stake_ix, program::ID as STAKE_PROGRAM_ID,
    sysvar::stake_history::ID as STAKE_HISTORY_SYSVAR_ID,
};

use crate::{
    bank_signer,
    events::{GroupEventHeader, SettleUnwindEvent},
    math_error,
    state::{bank::BankImpl, marginfi_group::MarginfiGroupImpl},
    MarginfiError, MarginfiResult,
};
use marginfi_type_crate::{
    constants::UNWIND_RECORD_SEED,
    types::{Bank, BankOperationalState, BankVaultType, MarginfiGroup, UnwindRecord},
};

/// (permissionless) Settle an unwind record once its stake has fully deactivated: move the
/// stake's lamports into the SOL bank's liquidity vault, refund the rent to the record's
/// `rent_recipient`, and release the record's pending principal. The borrow premium in it is now
/// booked as collected. Anything received above the principal (the stake's last-epoch rewards)
/// goes to SOL depositors through `asset_share_value`; a shortfall is written off against the
/// premium first, and the rest socialized to them.
///
/// If `rent_recipient` can't be credited (it has since become an executable account), the rent
/// goes to the vault instead, so it can't block the settlement.
///
/// Fails inside the Stake program while the stake is still deactivating.
pub fn settle_unwind(ctx: Context<SettleUnwind>) -> MarginfiResult {
    let accounts = &ctx.accounts;
    let record = *accounts.unwind_record.load()?;
    let sol_bank_key = accounts.sol_bank.key();
    let signer_seeds: &[&[&[u8]]] = bank_signer!(
        BankVaultType::Liquidity,
        sol_bank_key,
        accounts.sol_bank.load()?.liquidity_vault_authority_bump
    );

    let rent_to_vault = accounts.rent_recipient.executable;
    let vault = accounts.liquidity_vault.to_account_info();
    let stake_lamports = accounts.stake_account.lamports();
    let received_lamports = if rent_to_vault {
        stake_lamports
    } else {
        stake_lamports
            .checked_sub(record.stake_rent_prefund_lamports)
            .ok_or_else(math_error!())?
    };
    // The vault first: a partial withdraw must leave the stake's rent reserve behind, so the
    // rent refund only works as the final, full withdraw.
    withdraw_stake(accounts, vault.clone(), received_lamports, signer_seeds)?;
    if !rent_to_vault {
        withdraw_stake(
            accounts,
            accounts.rent_recipient.to_account_info(),
            record.stake_rent_prefund_lamports,
            signer_seeds,
        )?;
    }
    token::sync_native(CpiContext::new(
        accounts.token_program.key(),
        SyncNative {
            account: vault.clone(),
        },
    ))?;
    // After the last CPI, which would otherwise see an unbalanced lamport move. Closed into the
    // vault, the record's rent stays unsynced until the vault's next `sync_native`.
    accounts.unwind_record.close(if rent_to_vault {
        vault
    } else {
        accounts.rent_recipient.to_account_info()
    })?;

    let group = accounts.group.load()?;
    let mut bank = accounts.sol_bank.load_mut()?;
    bank.accrue_interest(
        Clock::get()?.unix_timestamp,
        &group,
        #[cfg(not(feature = "client"))]
        sol_bank_key,
    )?;
    book_unwind_settlement(
        &mut bank,
        received_lamports,
        record.principal_lamports,
        record.premium.into(),
    )?;
    bank.complete_tokenless_repayments_if_discharged();
    bank.update_bank_cache(&group)?;

    emit!(SettleUnwindEvent {
        header: GroupEventHeader {
            marginfi_group: accounts.group.key(),
            signer: None,
        },
        sol_bank: sol_bank_key,
        stake_account: accounts.stake_account.key(),
        principal_lamports: record.principal_lamports,
        received_lamports,
    });
    Ok(())
}

pub(super) fn book_unwind_settlement(
    bank: &mut Bank,
    received_lamports: u64,
    principal_lamports: u64,
    premium: I80F48,
) -> MarginfiResult {
    bank.pending_unwind_lamports = bank
        .pending_unwind_lamports
        .checked_sub(principal_lamports)
        .ok_or(MarginfiError::InternalLogicError)?;

    let premium_collected = if received_lamports >= principal_lamports {
        let total_shares: I80F48 = bank.total_asset_shares.into();
        if total_shares > I80F48::ZERO {
            let surplus_per_share = I80F48::from_num(received_lamports - principal_lamports)
                .checked_div(total_shares)
                .ok_or_else(math_error!())?;
            bank.asset_share_value = I80F48::from(bank.asset_share_value)
                .checked_add(surplus_per_share)
                .ok_or_else(math_error!())?
                .into();
        }
        premium
    } else {
        // Not expected: the redemption delivered at least the principal into the stake account,
        // and Solana stake isn't slashed. Kept as a safety net. The protocol's premium absorbs
        // the shortfall before depositors do.
        let shortfall = I80F48::from_num(principal_lamports - received_lamports);
        let premium_lost = premium.min(shortfall);
        let socialized = shortfall - premium_lost;
        if socialized > I80F48::ZERO && bank.socialize_loss(socialized)? {
            bank.config.operational_state = BankOperationalState::KilledByBankruptcy;
        }
        premium - premium_lost
    };
    bank.collected_premium_outstanding = I80F48::from(bank.collected_premium_outstanding)
        .checked_add(premium_collected)
        .ok_or_else(math_error!())?
        .into();
    Ok(())
}

fn withdraw_stake<'info>(
    accounts: &SettleUnwind<'info>,
    destination: AccountInfo<'info>,
    lamports: u64,
    signer_seeds: &[&[&[u8]]],
) -> MarginfiResult {
    invoke_signed(
        &stake_ix::withdraw(
            accounts.stake_account.key,
            accounts.liquidity_vault_authority.key,
            destination.key,
            lamports,
            None,
        ),
        &[
            accounts.stake_account.to_account_info(),
            destination,
            accounts.clock.to_account_info(),
            accounts.stake_history.to_account_info(),
            accounts.liquidity_vault_authority.to_account_info(),
            accounts.stake_program.to_account_info(),
        ],
        signer_seeds,
    )?;
    Ok(())
}

#[derive(Accounts)]
pub struct SettleUnwind<'info> {
    #[account(
        constraint = (
            !group.load()?.is_protocol_paused()
        ) @ MarginfiError::ProtocolPaused
    )]
    pub group: AccountLoader<'info, MarginfiGroup>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        has_one = liquidity_vault @ MarginfiError::InvalidLiquidityVault,
    )]
    pub sol_bank: AccountLoader<'info, Bank>,

    #[account(
        mut,
        seeds = [UNWIND_RECORD_SEED.as_bytes(), stake_account.key().as_ref()],
        bump = unwind_record.load()?.bump,
        has_one = sol_bank @ MarginfiError::InvalidBankAccount,
        has_one = rent_recipient @ MarginfiError::Unauthorized,
    )]
    pub unwind_record: AccountLoader<'info, UnwindRecord>,

    /// CHECK: bound to the record by its PDA seeds; the Stake program validates it.
    #[account(mut)]
    pub stake_account: UncheckedAccount<'info>,

    /// CHECK: checked against the record; skipped for the vault if executable (see above)
    #[account(mut)]
    pub rent_recipient: UncheckedAccount<'info>,

    #[account(mut)]
    pub liquidity_vault: Account<'info, TokenAccount>,

    /// CHECK: the SOL bank's liquidity vault authority, the stake's withdrawer
    #[account(
        seeds = [BankVaultType::Liquidity.get_authority_seed(), sol_bank.key().as_ref()],
        bump = sol_bank.load()?.liquidity_vault_authority_bump,
    )]
    pub liquidity_vault_authority: UncheckedAccount<'info>,

    /// CHECK: address checked
    #[account(address = STAKE_PROGRAM_ID)]
    pub stake_program: UncheckedAccount<'info>,
    pub clock: Sysvar<'info, Clock>,
    /// CHECK: address checked
    #[account(address = STAKE_HISTORY_SYSVAR_ID)]
    pub stake_history: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
}
