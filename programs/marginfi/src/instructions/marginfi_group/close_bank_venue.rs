//! `lending_pool_close_bank` for Kamino / JupLend banks: withdraws the bank's seed position into the
//! liquidity vault and closes the venue accounts, then closes the bank like the regular one.
// Glob: Anchor needs the nested `LendingPoolCloseBank`'s generated modules.
use super::close_bank::*;
use crate::bank_signer;
use crate::check;
use crate::state::bank::BankImpl;
use crate::{MarginfiError, MarginfiResult};
use anchor_lang::prelude::*;
use anchor_lang::system_program::{transfer, Transfer};
use anchor_spl::associated_token::{create_idempotent, AssociatedToken, Create};
use anchor_spl::token::{accessor, Token};
use anchor_spl::token_interface::{close_account, CloseAccount};
use juplend_mocks::juplend_earn::cpi::accounts::{UpdateRate, Withdraw as JuplendWithdrawCpi};
use juplend_mocks::juplend_earn::cpi::{update_rate, withdraw as juplend_withdraw};
use juplend_mocks::state::Lending as JuplendLending;
use kamino_mocks::kamino_lending::cpi::accounts::{
    DepositFarmsAccounts, RefreshObligation, RefreshReservesBatch,
    WithdrawObligationCollateralAndRedeemReserveCollateral,
    WithdrawObligationCollateralAndRedeemReserveCollateralV2,
};
use kamino_mocks::kamino_lending::cpi::{
    refresh_obligation, refresh_reserves_batch,
    withdraw_obligation_collateral_and_redeem_reserve_collateral_v2,
};
use marginfi_type_crate::{
    constants::{ASSET_TAG_JUPLEND, ASSET_TAG_KAMINO},
    pdas::{FARMS_PROGRAM_ID, JUPLEND_LIQUIDITY_PROGRAM_ID, KAMINO_PROGRAM_ID},
    types::BankVaultType,
};

pub fn lending_pool_close_bank_kamino(
    ctx: Context<LendingPoolCloseBankKamino>,
    force_close: Option<bool>,
) -> MarginfiResult {
    let a = &ctx.accounts;
    let c = &a.close;
    let bank = c.bank.load()?;
    check!(
        bank.config.asset_tag == ASSET_TAG_KAMINO,
        MarginfiError::WrongAssetTagForKaminoInstructions
    );

    // Never initialized (bank still `Uninitialized`) or already closed.
    if *a.obligation.owner == KAMINO_PROGRAM_ID {
        let bank_key = c.bank.key();
        let signer: &[&[&[u8]]] = bank_signer!(
            BankVaultType::Liquidity,
            bank_key,
            bank.liquidity_vault_authority_bump
        );
        let authority = c.liquidity_vault_authority.to_account_info();

        refresh_reserves_batch(
            CpiContext::new(KAMINO_PROGRAM_ID, RefreshReservesBatch {}).with_remaining_accounts(
                vec![
                    a.reserve.to_account_info(),
                    a.lending_market.to_account_info(),
                ],
            ),
            true,
        )?;
        refresh_obligation(
            CpiContext::new(
                KAMINO_PROGRAM_ID,
                RefreshObligation {
                    lending_market: a.lending_market.to_account_info(),
                    obligation: a.obligation.to_account_info(),
                },
            )
            .with_remaining_accounts(vec![a.reserve.to_account_info()]),
        )?;
        // Kamino closes the emptied obligation, rent to the authority.
        withdraw_obligation_collateral_and_redeem_reserve_collateral_v2(
            CpiContext::new_with_signer(
                KAMINO_PROGRAM_ID,
                WithdrawObligationCollateralAndRedeemReserveCollateralV2 {
                    withdraw_accounts: WithdrawObligationCollateralAndRedeemReserveCollateral {
                        owner: authority.clone(),
                        obligation: a.obligation.to_account_info(),
                        lending_market: a.lending_market.to_account_info(),
                        lending_market_authority: a.lending_market_authority.to_account_info(),
                        withdraw_reserve: a.reserve.to_account_info(),
                        reserve_liquidity_mint: c.mint.to_account_info(),
                        reserve_source_collateral: a.reserve_source_collateral.to_account_info(),
                        reserve_collateral_mint: a.reserve_collateral_mint.to_account_info(),
                        reserve_liquidity_supply: a.reserve_liquidity_supply.to_account_info(),
                        user_destination_liquidity: c.liquidity_vault.to_account_info(),
                        placeholder_user_destination_collateral: None,
                        collateral_token_program: a.collateral_token_program.to_account_info(),
                        liquidity_token_program: c.token_program.to_account_info(),
                        instruction_sysvar_account: c.instruction_sysvar.to_account_info(),
                    },
                    withdraw_farms_accounts: DepositFarmsAccounts {
                        obligation_farm_user_state: a
                            .obligation_farm_user_state
                            .as_ref()
                            .map(|acc| acc.to_account_info()),
                        reserve_farm_state: a
                            .reserve_farm_state
                            .as_ref()
                            .map(|acc| acc.to_account_info()),
                    },
                    farms_program: a.farms_program.to_account_info(),
                },
                signer,
            ),
            u64::MAX,
        )?;
        check!(
            a.obligation.data_is_empty(),
            MarginfiError::BankCannotClose,
            "Kamino obligation still open after withdrawing everything"
        );

        // The obligation's rent.
        transfer(
            CpiContext::new_with_signer(
                System::id(),
                Transfer {
                    from: authority.clone(),
                    to: c.admin.to_account_info(),
                },
                signer,
            ),
            authority.lamports(),
        )?;
    }

    drop(bank);
    close_bank(c, force_close)
}

pub fn lending_pool_close_bank_juplend(
    ctx: Context<LendingPoolCloseBankJuplend>,
    force_close: Option<bool>,
) -> MarginfiResult {
    let a = &ctx.accounts;
    let c = &a.close;
    let bank = c.bank.load()?;
    check!(
        bank.config.asset_tag == ASSET_TAG_JUPLEND,
        MarginfiError::WrongBankAssetTagForJuplendOperation
    );

    let bank_key = c.bank.key();
    let signer: &[&[&[u8]]] = bank_signer!(
        BankVaultType::Liquidity,
        bank_key,
        bank.liquidity_vault_authority_bump
    );
    let authority = c.liquidity_vault_authority.to_account_info();
    let token_program = c.token_program.to_account_info();
    let mint = c.mint.to_account_info();
    let f_token_vault = a.f_token_vault.to_account_info();
    let intermediary_ata = a.withdraw_intermediary_ata.to_account_info();

    // Only withdraws use this ATA, so it may not exist yet.
    create_idempotent(CpiContext::new(
        anchor_spl::associated_token::ID,
        Create {
            payer: c.admin.to_account_info(),
            associated_token: intermediary_ata.clone(),
            authority: authority.clone(),
            mint: mint.clone(),
            system_program: a.system_program.to_account_info(),
            token_program: token_program.clone(),
        },
    ))?;
    if accessor::amount(&f_token_vault)? > 0 {
        update_rate(CpiContext::new(
            juplend_mocks::ID,
            UpdateRate {
                lending: a.lending.to_account_info(),
                mint: mint.clone(),
                f_token_mint: a.f_token_mint.to_account_info(),
                supply_token_reserves_liquidity: a
                    .supply_token_reserves_liquidity
                    .to_account_info(),
                rewards_rate_model: a.rewards_rate_model.to_account_info(),
            },
        ))?;
        // `u64::MAX` redeems the whole fToken balance.
        juplend_withdraw(
            CpiContext::new_with_signer(
                juplend_mocks::ID,
                JuplendWithdrawCpi {
                    signer: authority.clone(),
                    owner_token_account: f_token_vault.clone(),
                    recipient_token_account: intermediary_ata.clone(),
                    lending_admin: a.lending_admin.to_account_info(),
                    lending: a.lending.to_account_info(),
                    mint: mint.clone(),
                    f_token_mint: a.f_token_mint.to_account_info(),
                    supply_token_reserves_liquidity: a
                        .supply_token_reserves_liquidity
                        .to_account_info(),
                    lending_supply_position_on_liquidity: a
                        .lending_supply_position_on_liquidity
                        .to_account_info(),
                    rate_model: a.rate_model.to_account_info(),
                    vault: a.vault.to_account_info(),
                    claim_account: Some(a.claim_account.to_account_info()),
                    liquidity: a.liquidity.to_account_info(),
                    liquidity_program: a.liquidity_program.to_account_info(),
                    rewards_rate_model: a.rewards_rate_model.to_account_info(),
                    token_program: token_program.clone(),
                    associated_token_program: a.associated_token_program.to_account_info(),
                    system_program: a.system_program.to_account_info(),
                },
                signer,
            ),
            u64::MAX,
        )?;
    }

    let redeemed = accessor::amount(&intermediary_ata)?;
    if redeemed > 0 {
        bank.withdraw_spl_transfer(
            redeemed,
            intermediary_ata.clone(),
            c.liquidity_vault.to_account_info(),
            authority.clone(),
            Some(&c.mint),
            token_program.clone(),
            signer,
            &[],
        )?;
    }
    for account in [f_token_vault, intermediary_ata] {
        close_account(CpiContext::new_with_signer(
            token_program.key(),
            CloseAccount {
                account,
                destination: c.admin.to_account_info(),
                authority: authority.clone(),
            },
            signer,
        ))?;
    }

    drop(bank);
    close_bank(c, force_close)
}

#[derive(Accounts)]
pub struct LendingPoolCloseBankKamino<'info> {
    pub close: LendingPoolCloseBank<'info>,

    /// May never have been initialized.
    /// CHECK: address checked against the bank
    #[account(
        mut,
        address = close.bank.load()?.integration_acc_2 @ MarginfiError::InvalidKaminoObligation,
    )]
    pub obligation: UncheckedAccount<'info>,

    /// CHECK: address checked against the bank
    #[account(
        mut,
        address = close.bank.load()?.integration_acc_1 @ MarginfiError::InvalidKaminoReserve,
    )]
    pub reserve: UncheckedAccount<'info>,

    /// CHECK: validated by Kamino
    pub lending_market: UncheckedAccount<'info>,

    /// CHECK: validated by Kamino
    pub lending_market_authority: UncheckedAccount<'info>,

    /// CHECK: validated by Kamino
    #[account(mut)]
    pub reserve_liquidity_supply: UncheckedAccount<'info>,

    /// CHECK: validated by Kamino
    #[account(mut)]
    pub reserve_collateral_mint: UncheckedAccount<'info>,

    /// CHECK: validated by Kamino
    #[account(mut)]
    pub reserve_source_collateral: UncheckedAccount<'info>,

    /// CHECK: validated by Kamino; omit if the reserve has no farm
    #[account(mut)]
    pub obligation_farm_user_state: Option<UncheckedAccount<'info>>,

    /// CHECK: validated by Kamino; omit if the reserve has no farm
    #[account(mut)]
    pub reserve_farm_state: Option<UncheckedAccount<'info>>,

    /// CHECK: address checked
    #[account(address = KAMINO_PROGRAM_ID)]
    pub kamino_program: UncheckedAccount<'info>,

    /// CHECK: address checked
    #[account(address = FARMS_PROGRAM_ID)]
    pub farms_program: UncheckedAccount<'info>,

    pub collateral_token_program: Program<'info, Token>,

    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
pub struct LendingPoolCloseBankJuplend<'info> {
    pub close: LendingPoolCloseBank<'info>,

    #[account(
        mut,
        address = close.bank.load()?.integration_acc_1 @ MarginfiError::InvalidJuplendLending,
        has_one = f_token_mint @ MarginfiError::InvalidJuplendLending,
    )]
    pub lending: AccountLoader<'info, JuplendLending>,

    /// CHECK: checked against `lending`
    #[account(mut)]
    pub f_token_mint: UncheckedAccount<'info>,

    /// CHECK: address checked against the bank
    #[account(
        mut,
        address = close.bank.load()?.integration_acc_2 @ MarginfiError::InvalidJuplendFTokenVault,
    )]
    pub f_token_vault: UncheckedAccount<'info>,

    /// May not exist yet.
    /// CHECK: address checked against the bank
    #[account(
        mut,
        address = close.bank.load()?.integration_acc_3
            @ MarginfiError::InvalidJuplendWithdrawIntermediaryAta,
    )]
    pub withdraw_intermediary_ata: UncheckedAccount<'info>,

    /// CHECK: validated by JupLend
    pub lending_admin: UncheckedAccount<'info>,

    /// CHECK: checked against `lending`
    #[account(
        mut,
        constraint = supply_token_reserves_liquidity.key() == lending.load()?.token_reserves_liquidity
            @ MarginfiError::InvalidJuplendLending,
    )]
    pub supply_token_reserves_liquidity: UncheckedAccount<'info>,

    /// CHECK: checked against `lending`
    #[account(
        mut,
        constraint = lending_supply_position_on_liquidity.key()
            == lending.load()?.supply_position_on_liquidity
            @ MarginfiError::InvalidJuplendLending,
    )]
    pub lending_supply_position_on_liquidity: UncheckedAccount<'info>,

    /// CHECK: validated by JupLend
    pub rate_model: UncheckedAccount<'info>,

    /// CHECK: validated by JupLend
    #[account(mut)]
    pub vault: UncheckedAccount<'info>,

    /// CHECK: validated by JupLend
    #[account(mut)]
    pub claim_account: UncheckedAccount<'info>,

    /// CHECK: validated by JupLend
    #[account(mut)]
    pub liquidity: UncheckedAccount<'info>,

    /// CHECK: address checked
    #[account(address = JUPLEND_LIQUIDITY_PROGRAM_ID)]
    pub liquidity_program: UncheckedAccount<'info>,

    /// CHECK: checked against `lending`
    #[account(
        constraint = rewards_rate_model.key() == lending.load()?.rewards_rate_model
            @ MarginfiError::InvalidJuplendLending,
    )]
    pub rewards_rate_model: UncheckedAccount<'info>,

    /// CHECK: address checked
    #[account(address = juplend_mocks::ID)]
    pub juplend_program: UncheckedAccount<'info>,

    pub associated_token_program: Program<'info, AssociatedToken>,

    pub system_program: Program<'info, System>,
}
