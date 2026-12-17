use crate::bank_signer;
use crate::check;
use crate::ix_utils;
use crate::state::bank::BankImpl;
use crate::utils::NumTraitsWithTolerance;
use crate::{MarginfiError, MarginfiResult};
use anchor_lang::prelude::*;
use anchor_spl::token::accessor;
use anchor_spl::token_interface::{
    close_account, CloseAccount, Mint, TokenAccount, TokenInterface,
};
use fixed::types::I80F48;
use marginfi_type_crate::{
    constants::{
        ASSET_TAG_JUPLEND, ASSET_TAG_KAMINO, ASSET_TAG_SOLEND, CLOSE_ENABLED_FLAG,
        FEE_VAULT_AUTHORITY_SEED, FEE_VAULT_SEED, INSURANCE_VAULT_AUTHORITY_SEED,
        INSURANCE_VAULT_SEED, LIQUIDITY_VAULT_AUTHORITY_SEED, LIQUIDITY_VAULT_SEED,
        ZERO_AMOUNT_THRESHOLD,
    },
    types::{Bank, BankVaultType, MarginfiGroup},
};
/// * force_close - (admin escape hatch) when `Some(true)`, skips the `CLOSE_ENABLED_FLAG` and
///   open-position checks. Intended for legacy pre-0.1.4 banks whose position count is
///   non-authoritative. The zero owned shares/zero emissions checks are always enforced. Shares
///   destroyed by `admin_close_bankrupt_account` belong to nobody and do not prevent closure.
pub fn close_bank(ctx: Context<CloseBank>, force_close: Option<bool>) -> MarginfiResult {
    let asset_tag = ctx.accounts.bank.load()?.config.asset_tag;
    match asset_tag {
        ASSET_TAG_KAMINO => msg!("use close_bank_kamino"),
        ASSET_TAG_JUPLEND => msg!("use close_bank_juplend"),
        ASSET_TAG_SOLEND => msg!("closing Solend banks is not supported"),
        // Drift too: its user and any position remain on Drift.
        _ => return sweep_and_close(ctx.accounts, force_close),
    }
    err!(MarginfiError::BankCannotClose)
}

/// Sweeps the vaults to the admin, then closes them and the bank.
pub(super) fn sweep_and_close(accounts: &CloseBank, force_close: Option<bool>) -> MarginfiResult {
    ix_utils::check_no_durable_nonce(&accounts.instruction_sysvar)?;

    let mut group = accounts.group.load_mut()?;
    // Note: Groups created prior to 0.1.2 have a non-authoritative count here, so subtraction
    // without saturation could reduce the count below zero.
    group.banks = group.banks.saturating_sub(1);

    let bank = accounts.bank.load()?;

    if !force_close.unwrap_or(false) {
        // banks created prior to 0.1.4 can never be closed because we cannot guarantee an accurate
        // position count for those banks.
        check!(
            bank.get_flag(CLOSE_ENABLED_FLAG),
            MarginfiError::BankCannotClose,
            "Only banks created in 0.1.4 and later can close"
        );
        check!(
            bank.lending_position_count == 0 && bank.borrowing_position_count == 0,
            MarginfiError::BankCannotClose,
            "Only banks with no open positions can close"
        );
    }
    // Destroyed shares belong to nobody, so they don't keep the bank open.
    let owned_asset_shares =
        I80F48::from(bank.total_asset_shares) - I80F48::from(bank.destroyed_asset_shares);
    check!(
        owned_asset_shares.is_zero_with_tolerance(ZERO_AMOUNT_THRESHOLD)
            && I80F48::from(bank.total_liability_shares)
                .is_zero_with_tolerance(ZERO_AMOUNT_THRESHOLD),
        MarginfiError::BankCannotClose
    );
    check!(
        I80F48::from(bank.emissions_remaining).is_zero_with_tolerance(ZERO_AMOUNT_THRESHOLD),
        MarginfiError::BankCannotClose
    );

    // What the protocol is owed must not be swept to the admin. The collect instructions pay
    // min(owed, vault), so they always unblock this. Sub-unit dust is uncollectable.
    let owes_protocol = I80F48::from(bank.collected_program_fees_outstanding) >= I80F48::ONE
        || I80F48::from(bank.collected_premium_outstanding) >= I80F48::ONE;
    check!(
        !owes_protocol || accessor::amount(&accounts.liquidity_vault.to_account_info())? == 0,
        MarginfiError::BankCannotClose,
        "collect the program fees and premium before closing the bank"
    );

    // No owned shares remain. Sweep all local vaults before Anchor closes the bank and discards
    // its share accounting. Venue-specific close instructions redeem their positions first.
    let bank_key = accounts.bank.key();
    for (vault_type, vault, authority, authority_bump) in [
        (
            BankVaultType::Liquidity,
            &accounts.liquidity_vault,
            &accounts.liquidity_vault_authority,
            bank.liquidity_vault_authority_bump,
        ),
        (
            BankVaultType::Insurance,
            &accounts.insurance_vault,
            &accounts.insurance_vault_authority,
            bank.insurance_vault_authority_bump,
        ),
        (
            BankVaultType::Fee,
            &accounts.fee_vault,
            &accounts.fee_vault_authority,
            bank.fee_vault_authority_bump,
        ),
    ] {
        let signer: &[&[&[u8]]] = bank_signer!(vault_type, bank_key, authority_bump);
        // Read from the account: a venue withdrawal may have just paid into the liquidity vault.
        let amount = accessor::amount(&vault.to_account_info())?;
        if amount > 0 {
            bank.withdraw_spl_transfer(
                amount,
                vault.to_account_info(),
                accounts.admin_token_account.to_account_info(),
                authority.to_account_info(),
                Some(&accounts.mint),
                accounts.token_program.to_account_info(),
                signer,
                &[],
            )?;
        }
        close_account(CpiContext::new_with_signer(
            accounts.token_program.key(),
            CloseAccount {
                account: vault.to_account_info(),
                destination: accounts.admin.to_account_info(),
                authority: authority.to_account_info(),
            },
            signer,
        ))?;
    }

    Ok(())
}

#[derive(Accounts)]
pub struct CloseBank<'info> {
    #[account(
        mut,
        has_one = admin @ MarginfiError::Unauthorized,
    )]
    pub group: AccountLoader<'info, MarginfiGroup>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        has_one = mint @ MarginfiError::InvalidMint,
        close = admin,
    )]
    pub bank: AccountLoader<'info, Bank>,

    #[account(mut)]
    pub admin: Signer<'info>,

    /// CHECK: instruction sysvar
    #[account(address = solana_instructions_sysvar::id())]
    pub instruction_sysvar: UncheckedAccount<'info>,

    pub mint: Box<InterfaceAccount<'info, Mint>>,

    #[account(
        mut,
        token::mint = mint,
        token::authority = admin,
        token::token_program = token_program,
    )]
    pub admin_token_account: Box<InterfaceAccount<'info, TokenAccount>>,

    #[account(
        mut,
        seeds = [LIQUIDITY_VAULT_SEED.as_bytes(), bank.key().as_ref()],
        bump = bank.load()?.liquidity_vault_bump,
    )]
    pub liquidity_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// Writable for the venue withdrawals.
    /// CHECK: PDA, seeds checked
    #[account(
        mut,
        seeds = [LIQUIDITY_VAULT_AUTHORITY_SEED.as_bytes(), bank.key().as_ref()],
        bump = bank.load()?.liquidity_vault_authority_bump,
    )]
    pub liquidity_vault_authority: UncheckedAccount<'info>,

    #[account(
        mut,
        seeds = [INSURANCE_VAULT_SEED.as_bytes(), bank.key().as_ref()],
        bump = bank.load()?.insurance_vault_bump,
    )]
    pub insurance_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// CHECK: PDA, seeds checked
    #[account(
        seeds = [INSURANCE_VAULT_AUTHORITY_SEED.as_bytes(), bank.key().as_ref()],
        bump = bank.load()?.insurance_vault_authority_bump,
    )]
    pub insurance_vault_authority: UncheckedAccount<'info>,

    #[account(
        mut,
        seeds = [FEE_VAULT_SEED.as_bytes(), bank.key().as_ref()],
        bump = bank.load()?.fee_vault_bump,
    )]
    pub fee_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// CHECK: PDA, seeds checked
    #[account(
        seeds = [FEE_VAULT_AUTHORITY_SEED.as_bytes(), bank.key().as_ref()],
        bump = bank.load()?.fee_vault_authority_bump,
    )]
    pub fee_vault_authority: UncheckedAccount<'info>,

    pub token_program: Interface<'info, TokenInterface>,
}
