use crate::{
    check,
    events::{GroupEventHeader, LendingPoolBankUnwindConfigureEvent},
    ix_utils, MarginfiError, MarginfiResult,
};
use anchor_lang::prelude::*;
use anchor_spl::token::spl_token::native_mint;
use marginfi_type_crate::{
    constants::UNWIND_CONFIG_SEED,
    types::{is_marginfi_asset_tag, Bank, MarginfiGroup, UnwindConfig},
};

const MIN_FEE_MULTIPLIER_BPS: u32 = 10_000;
const MAX_FEE_MULTIPLIER_BPS: u32 = 30_000;
const MAX_PENDING_UNWIND_BPS: u32 = 5_000;

/// (admin only) Enable LST unwinds into a SOL bank. See `UnwindConfig` for the parameters.
pub fn lending_pool_init_bank_unwind(
    ctx: Context<LendingPoolInitBankUnwind>,
    fee_multiplier_bps: u32,
    max_pending_unwind_bps: u32,
    min_unwind_lamports: u64,
) -> MarginfiResult {
    ix_utils::check_no_durable_nonce(&ctx.accounts.instruction_sysvar)?;
    let mut config = ctx.accounts.unwind_config.load_init()?;
    config.bump = ctx.bumps.unwind_config;
    set_unwind_config(
        &mut config,
        fee_multiplier_bps,
        max_pending_unwind_bps,
        min_unwind_lamports,
    )?;
    emit_configured(
        ctx.accounts.group.key(),
        ctx.accounts.admin.key(),
        ctx.accounts.sol_bank.key(),
        &config,
    );
    Ok(())
}

/// (admin only) Update a SOL bank's unwind settings. A zero cap stops new unwinds; open records
/// still settle.
pub fn lending_pool_configure_bank_unwind(
    ctx: Context<LendingPoolConfigureBankUnwind>,
    fee_multiplier_bps: u32,
    max_pending_unwind_bps: u32,
    min_unwind_lamports: u64,
) -> MarginfiResult {
    ix_utils::check_no_durable_nonce(&ctx.accounts.instruction_sysvar)?;
    let mut config = ctx.accounts.unwind_config.load_mut()?;
    set_unwind_config(
        &mut config,
        fee_multiplier_bps,
        max_pending_unwind_bps,
        min_unwind_lamports,
    )?;
    emit_configured(
        ctx.accounts.group.key(),
        ctx.accounts.admin.key(),
        ctx.accounts.sol_bank.key(),
        &config,
    );
    Ok(())
}

fn emit_configured(group: Pubkey, admin: Pubkey, sol_bank: Pubkey, config: &UnwindConfig) {
    msg!(
        "unwind config: fee multiplier {} bps, max pending {} bps, min {} lamports",
        config.fee_multiplier_bps,
        config.max_pending_unwind_bps,
        config.min_unwind_lamports
    );
    emit!(LendingPoolBankUnwindConfigureEvent {
        header: GroupEventHeader {
            marginfi_group: group,
            signer: Some(admin),
        },
        sol_bank,
        fee_multiplier_bps: config.fee_multiplier_bps,
        max_pending_unwind_bps: config.max_pending_unwind_bps,
        min_unwind_lamports: config.min_unwind_lamports,
    });
}

fn set_unwind_config(
    config: &mut UnwindConfig,
    fee_multiplier_bps: u32,
    max_pending_unwind_bps: u32,
    min_unwind_lamports: u64,
) -> MarginfiResult {
    check!(
        (MIN_FEE_MULTIPLIER_BPS..=MAX_FEE_MULTIPLIER_BPS).contains(&fee_multiplier_bps)
            && max_pending_unwind_bps <= MAX_PENDING_UNWIND_BPS,
        MarginfiError::InvalidConfig
    );
    config.fee_multiplier_bps = fee_multiplier_bps;
    config.max_pending_unwind_bps = max_pending_unwind_bps;
    config.min_unwind_lamports = min_unwind_lamports;
    Ok(())
}

#[derive(Accounts)]
pub struct LendingPoolInitBankUnwind<'info> {
    #[account(has_one = admin @ MarginfiError::Unauthorized)]
    pub group: AccountLoader<'info, MarginfiGroup>,

    #[account(mut)]
    pub admin: Signer<'info>,

    #[account(
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = sol_bank.load()?.mint == native_mint::ID @ MarginfiError::InvalidMint,
        constraint = is_marginfi_asset_tag(sol_bank.load()?.config.asset_tag)
            @ MarginfiError::WrongAssetTagForStandardInstructions,
    )]
    pub sol_bank: AccountLoader<'info, Bank>,

    #[account(
        init,
        payer = admin,
        space = 8 + UnwindConfig::LEN,
        seeds = [UNWIND_CONFIG_SEED.as_bytes(), sol_bank.key().as_ref()],
        bump
    )]
    pub unwind_config: AccountLoader<'info, UnwindConfig>,

    pub system_program: Program<'info, System>,

    /// CHECK: instruction sysvar
    #[account(address = solana_instructions_sysvar::id())]
    pub instruction_sysvar: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct LendingPoolConfigureBankUnwind<'info> {
    #[account(has_one = admin @ MarginfiError::Unauthorized)]
    pub group: AccountLoader<'info, MarginfiGroup>,

    pub admin: Signer<'info>,

    #[account(has_one = group @ MarginfiError::InvalidGroup)]
    pub sol_bank: AccountLoader<'info, Bank>,

    #[account(
        mut,
        seeds = [UNWIND_CONFIG_SEED.as_bytes(), sol_bank.key().as_ref()],
        bump = unwind_config.load()?.bump
    )]
    pub unwind_config: AccountLoader<'info, UnwindConfig>,

    /// CHECK: instruction sysvar
    #[account(address = solana_instructions_sysvar::id())]
    pub instruction_sysvar: UncheckedAccount<'info>,
}
