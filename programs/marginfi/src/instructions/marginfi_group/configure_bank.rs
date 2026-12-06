use crate::events::{
    GroupEventHeader, LendingPoolBankConfigureEvent, LendingPoolBankConfigureFrozenEvent,
};
use crate::ix_utils;
use crate::prelude::MarginfiError;
use crate::state::bank::BankImpl;
use crate::state::emode::{
    check_same_asset_fee, check_same_asset_weight_ordering, EmodeSettingsImpl,
};
use crate::state::marginfi_group::MarginfiGroupImpl;
use crate::MarginfiResult;
use crate::{check, utils};
use anchor_lang::prelude::*;
use anchor_spl::token_2022::{transfer_checked, TransferChecked};
use anchor_spl::token_interface::{Mint, TokenAccount, TokenInterface};
use fixed::types::I80F48;
use marginfi_type_crate::{
    constants::{
        CIRCUIT_BREAKER_ENABLED, EMISSIONS_STREAM_MAX_SECONDS, EMISSIONS_STREAM_MIN_SECONDS,
        FREEZE_SETTINGS,
    },
    types::{
        is_marginfi_asset_tag, Bank, BankConfigFast, BankConfigGov, BankConfigOpt,
        BankOperationalState, MarginfiGroup,
    },
};

fn fast_admin_can_transition_bank_state(
    current_state: BankOperationalState,
    new_state: BankOperationalState,
) -> bool {
    match new_state {
        // Pausing is always an allowed emergency action. Program-only states are still protected
        // by the checks in BankImpl::configure.
        BankOperationalState::Paused => true,
        BankOperationalState::ReduceOnly => matches!(
            current_state,
            BankOperationalState::Operational
                | BankOperationalState::ReduceOnly
                | BankOperationalState::ReduceOnlyWithBorrowingPower
        ),
        BankOperationalState::ReduceOnlyWithBorrowingPower => {
            matches!(
                current_state,
                BankOperationalState::Operational
                    | BankOperationalState::ReduceOnlyWithBorrowingPower
            )
        }
        _ => false,
    }
}

pub fn lending_pool_configure_bank(
    ctx: Context<LendingPoolConfigureBank>,
    bank_config: BankConfigFast,
) -> MarginfiResult {
    ix_utils::check_no_durable_nonce(&ctx.accounts.instruction_sysvar)?;

    let group = ctx.accounts.group.load()?;
    let mut bank = ctx.accounts.bank.load_mut()?;
    if let Some(new_state) = bank_config.operational_state {
        check!(
            fast_admin_can_transition_bank_state(bank.config.operational_state, new_state),
            MarginfiError::InvalidFastBankOperationalState
        );
    }
    configure_bank(
        &mut bank,
        &group,
        bank_config.into(),
        ctx.accounts.group.key(),
        ctx.accounts.bank.key(),
        ctx.accounts.admin.key(),
    )
}

/// Configure governance-controlled bank parameters with the slow, timelocked governance admin.
pub fn lending_pool_configure_bank_gov(
    ctx: Context<LendingPoolConfigureBankGov>,
    bank_config: BankConfigGov,
) -> MarginfiResult {
    ix_utils::check_no_durable_nonce(&ctx.accounts.instruction_sysvar)?;

    check!(
        matches!(
            bank_config.operational_state,
            None | Some(BankOperationalState::Operational)
        ),
        MarginfiError::InvalidGovernanceBankOperationalState
    );

    let group = ctx.accounts.group.load()?;
    let mut bank = ctx.accounts.bank.load_mut()?;
    configure_bank(
        &mut bank,
        &group,
        bank_config.into(),
        ctx.accounts.group.key(),
        ctx.accounts.bank.key(),
        ctx.accounts.governance_admin.key(),
    )
}

fn configure_bank(
    bank: &mut Bank,
    group: &MarginfiGroup,
    bank_config: BankConfigOpt,
    group_key: Pubkey,
    bank_key: Pubkey,
    signer: Pubkey,
) -> MarginfiResult {
    // If settings are frozen, you can only update the deposit and borrow limits, everything else is ignored.
    if bank.get_flag(FREEZE_SETTINGS) {
        bank.configure_unfrozen_fields_only(&bank_config)?;

        msg!("WARN: Only deposit+borrow limits updated. Other settings IGNORED for frozen banks!");

        emit!(LendingPoolBankConfigureFrozenEvent {
            header: GroupEventHeader {
                marginfi_group: group_key,
                signer: Some(signer)
            },
            bank: bank_key,
            mint: bank.mint,
            deposit_limit: bank.config.deposit_limit,
            borrow_limit: bank.config.borrow_limit,
        });
    } else {
        // Consume the interest freeze before the disable: accrual excludes the halted time up to
        // now and restarts from here.
        if bank_config.circuit_breaker_enabled == Some(false)
            && bank.get_flag(CIRCUIT_BREAKER_ENABLED)
        {
            bank.accrue_interest(
                Clock::get()?.unix_timestamp,
                group,
                #[cfg(not(feature = "client"))]
                bank_key,
            )?;
        }

        let previous_liability_weight_init: I80F48 = bank.config.liability_weight_init.into();
        let previous_liability_weight_maint: I80F48 = bank.config.liability_weight_maint.into();

        // Settings are not frozen, everything updates
        bank.configure(&bank_config)?;
        msg!("Bank configured!");

        let fees_changed = bank_config.liquidation_liquidator_fee.is_some()
            || bank_config.liquidation_insurance_fee.is_some();
        // `configure_gov` can lower the group caps below stored entries without re-checking banks.
        if fees_changed
            || bank_config.liability_weight_init.is_some()
            || bank_config.liability_weight_maint.is_some()
        {
            let total_liquidation_fee = bank.total_liquidation_fee();
            bank.emode.validate_entries_with_liability_weights(
                &bank.config,
                total_liquidation_fee,
                group.emode_max_init_leverage,
                group.emode_max_maint_leverage,
            )?;
        }
        // Lower initial or higher maintenance liability weights cannot worsen an already inverted
        // same-asset-emode ordering, even if they do not fix the inversion.
        if I80F48::from(bank.config.liability_weight_init) > previous_liability_weight_init
            || I80F48::from(bank.config.liability_weight_maint) < previous_liability_weight_maint
        {
            check_same_asset_weight_ordering(bank, group)?;
        }
        if fees_changed {
            check_same_asset_fee(bank, group)?;
        }

        emit!(LendingPoolBankConfigureEvent {
            header: GroupEventHeader {
                marginfi_group: group_key,
                signer: Some(signer)
            },
            bank: bank_key,
            mint: bank.mint,
            config: bank_config,
        });
    }

    Ok(())
}

#[derive(Accounts)]
pub struct LendingPoolConfigureBank<'info> {
    #[account(has_one = admin @ MarginfiError::Unauthorized)]
    pub group: AccountLoader<'info, MarginfiGroup>,

    pub admin: Signer<'info>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
    )]
    pub bank: AccountLoader<'info, Bank>,

    /// CHECK: instruction sysvar
    #[account(address = solana_instructions_sysvar::id())]
    pub instruction_sysvar: UncheckedAccount<'info>,
}

#[derive(Accounts)]
pub struct LendingPoolConfigureBankGov<'info> {
    #[account(has_one = governance_admin @ MarginfiError::Unauthorized)]
    pub group: AccountLoader<'info, MarginfiGroup>,

    pub governance_admin: Signer<'info>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
    )]
    pub bank: AccountLoader<'info, Bank>,

    /// CHECK: instruction sysvar
    #[account(address = solana_instructions_sysvar::id())]
    pub instruction_sysvar: UncheckedAccount<'info>,
}

/// Permissionlessly deposit same-mint emissions directly into the bank liquidity vault,
/// increasing depositor value through asset share value, all at once.
pub fn lending_pool_emissions_deposit(
    ctx: Context<LendingPoolEmissionsDeposit>,
    amount: u64,
) -> MarginfiResult {
    if amount == 0 {
        return Ok(());
    }

    let clock = Clock::get()?;
    let mut bank = ctx.accounts.bank.load_mut()?;
    let group = ctx.accounts.group.load()?;

    ctx.accounts
        .receive_emissions(&mut bank, &group, amount, &clock)?;

    bank.pay_emissions_at_once(amount)?;

    bank.update_bank_cache(&group)?;

    msg!(
        "Deposited {} same-bank emissions into liquidity vault",
        amount
    );

    Ok(())
}

/// Permissionlessly deposit same-mint emissions into the bank liquidity vault. They are added to
/// asset share value only as accrual pays them out over the next `seconds`.
pub fn lending_pool_emissions_deposit_streamed(
    ctx: Context<LendingPoolEmissionsDeposit>,
    amount: u64,
    seconds: u64,
) -> MarginfiResult {
    check!(
        (EMISSIONS_STREAM_MIN_SECONDS..=EMISSIONS_STREAM_MAX_SECONDS).contains(&seconds),
        MarginfiError::EmissionsUpdateError,
        "Emissions stream period is out of range"
    );
    if amount == 0 {
        return Ok(());
    }

    let clock = Clock::get()?;
    let mut bank = ctx.accounts.bank.load_mut()?;
    let group = ctx.accounts.group.load()?;

    ctx.accounts
        .receive_emissions(&mut bank, &group, amount, &clock)?;
    bank.stream_emissions(amount, seconds)?;

    bank.update_bank_cache(&group)?;

    msg!(
        "Deposited {} same-bank emissions to stream over {} seconds",
        amount,
        seconds
    );

    Ok(())
}

/// Permissionlessly deposit same-mint emissions into the bank liquidity vault. Accrual adds them
/// to asset share value at the bank's emissions target APR on its deposits, until they run out.
pub fn lending_pool_emissions_deposit_targeted(
    ctx: Context<LendingPoolEmissionsDeposit>,
    amount: u64,
) -> MarginfiResult {
    if amount == 0 {
        return Ok(());
    }

    let clock = Clock::get()?;
    let mut bank = ctx.accounts.bank.load_mut()?;
    let group = ctx.accounts.group.load()?;

    ctx.accounts
        .receive_emissions(&mut bank, &group, amount, &clock)?;
    bank.fund_emissions_target(amount)?;

    bank.update_bank_cache(&group)?;

    msg!(
        "Deposited {} same-bank emissions to pay at the target APR",
        amount
    );

    Ok(())
}

/// Sets the yearly rate the bank's emissions target budget is paid at.
pub fn lending_pool_set_emissions_target_apr(
    ctx: Context<LendingPoolSetEmissionsTargetApr>,
    apr: u32,
) -> MarginfiResult {
    let clock = Clock::get()?;
    let mut bank = ctx.accounts.bank.load_mut()?;
    let group = ctx.accounts.group.load()?;

    bank.set_emissions_target_apr(
        apr,
        clock.unix_timestamp,
        &group,
        #[cfg(not(feature = "client"))]
        ctx.accounts.bank.key(),
    )
}

#[derive(Accounts)]
pub struct LendingPoolSetEmissionsTargetApr<'info> {
    #[account(
        constraint = (
            !group.load()?.is_protocol_paused()
        ) @ MarginfiError::ProtocolPaused
    )]
    pub group: AccountLoader<'info, MarginfiGroup>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        has_one = emissions_target_funder @ MarginfiError::Unauthorized,
        constraint = is_marginfi_asset_tag(bank.load()?.config.asset_tag)
            @ MarginfiError::WrongAssetTagForStandardInstructions,
    )]
    pub bank: AccountLoader<'info, Bank>,

    pub emissions_target_funder: Signer<'info>,
}

#[derive(Accounts)]
pub struct LendingPoolEmissionsDeposit<'info> {
    #[account(
        constraint = (
            !group.load()?.is_protocol_paused()
        ) @ MarginfiError::ProtocolPaused
    )]
    pub group: AccountLoader<'info, MarginfiGroup>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        has_one = mint @ MarginfiError::InvalidEmissionsMint,
        has_one = liquidity_vault @ MarginfiError::InvalidLiquidityVault,
        constraint = is_marginfi_asset_tag(bank.load()?.config.asset_tag)
            @ MarginfiError::WrongAssetTagForStandardInstructions,
    )]
    pub bank: AccountLoader<'info, Bank>,

    pub mint: InterfaceAccount<'info, Mint>,

    /// NOTE: This is a TokenAccount, spl transfer will validate it.
    ///
    /// CHECK: Account provided only for funding rewards
    #[account(mut)]
    pub emissions_funding_account: UncheckedAccount<'info>,

    #[account(mut)]
    pub depositor: Signer<'info>,

    #[account(mut)]
    pub liquidity_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    pub token_program: Interface<'info, TokenInterface>,
}

impl<'info> LendingPoolEmissionsDeposit<'info> {
    /// Checks `bank` can take same-mint emissions, accrues it, and moves `amount` from the funding
    /// account into the liquidity vault.
    fn receive_emissions(
        &self,
        bank: &mut Bank,
        group: &MarginfiGroup,
        amount: u64,
        clock: &Clock,
    ) -> MarginfiResult {
        utils::validate_bank_state(
            bank,
            utils::InstructionKind::FailsIfPausedOrReduceState,
            true,
        )?;

        // Reject mints with non-zero transfer fees or active transfer hooks.
        let mint_ai = self.mint.to_account_info();
        check!(
            !utils::nonzero_fee(mint_ai.clone(), clock.epoch)?,
            MarginfiError::InvalidTransfer
        );
        check!(
            !utils::has_transfer_hook(mint_ai)?,
            MarginfiError::InvalidTransfer
        );

        bank.check_min_emissions_share_supply()?;

        bank.accrue_interest(
            clock.unix_timestamp,
            group,
            #[cfg(not(feature = "client"))]
            self.bank.key(),
        )?;

        transfer_checked(
            CpiContext::new(
                self.token_program.key(),
                TransferChecked {
                    from: self.emissions_funding_account.to_account_info(),
                    to: self.liquidity_vault.to_account_info(),
                    authority: self.depositor.to_account_info(),
                    mint: self.mint.to_account_info(),
                },
            ),
            amount,
            self.mint.decimals,
        )
    }
}
