use anchor_lang::prelude::*;
use anchor_spl::associated_token::get_associated_token_address_with_program_id;
use fixed::types::I80F48;
use marginfi_type_crate::{
    constants::{
        IS_T22, LIQUIDITY_VAULT_AUTHORITY_SEED, REBALANCE_FEE_POOL_SEED, ZERO_AMOUNT_THRESHOLD,
    },
    types::{
        is_marginfi_asset_tag, Bank, BankOperationalState, BankVaultType, MarginfiAccount,
        MarginfiGroup, RiskTier, ACCOUNT_DISABLED, ACCOUNT_FROZEN, ACCOUNT_IN_DELEVERAGE,
        ACCOUNT_IN_FLASHLOAN, ACCOUNT_IN_ORDER_EXECUTION, ACCOUNT_IN_REBALANCE,
        ACCOUNT_IN_RECEIVERSHIP, ACCOUNT_IN_RISK_ADMIN_LIQUIDATION, SECONDS_PER_DAY,
    },
};

use crate::{
    bank_signer, check,
    events::{AccountEventHeader, AdminCloseBankruptAccountEvent, PurgedBalance},
    instructions::marginfi_account::pay_from_fee_pool,
    ix_utils, math_error,
    state::{
        bank::BankImpl,
        marginfi_account::{BalanceImpl, BankAccountWrapper},
    },
    utils::{self, NumTraitsWithTolerance},
    MarginfiError, MarginfiResult,
};

/// (risk admin only) Close an account disabled by `lending_pool_handle_bankruptcy`, which blocks
/// every other close path. The account must have been inactive for 60 days, so indexers have time
/// to record it, and have no open orders (keepers may close the orders of disabled accounts).
/// Each active balance is purged against its bank:
/// * Isolated-tier deposits of at least one native token are seized to the global fee wallet's
///   ATA. Bankruptcy values them at zero, so they may be worth real tokens; the owner couldn't
///   withdraw them from the disabled account anyway, and can be compensated off-chain.
/// * Other asset shares move to the bank's `destroyed_asset_shares` without moving tokens, so
///   integration banks work too. They stay in `total_asset_shares`, which keeps matching the
///   tokens.
/// * Liability shares of any size are removed and their value socialized among depositors, which
///   may kill the bank. Insurance isn't used, so settle debt worth $0.10 or more with
///   `lending_pool_handle_bankruptcy` first.
///
/// Rent and the rebalance fee pool go to the global fee wallet.
///
/// Remaining accounts:
/// 1. One writable bank per active balance, in balance order. No oracles.
/// 2. Then, for each isolated deposit to seize, in balance order: liquidity vault (writable),
///    liquidity vault authority, global fee wallet's ATA for the mint (writable, must exist),
///    token program, and the mint for Token-2022 banks.
pub fn admin_close_bankrupt_account<'info>(
    ctx: Context<'info, AdminCloseBankruptAccount<'info>>,
) -> MarginfiResult {
    ix_utils::check_no_durable_nonce(&ctx.accounts.instruction_sysvar)?;

    let group_key = ctx.accounts.group.key();
    let group = ctx.accounts.group.load()?;
    let mut marginfi_account = ctx.accounts.marginfi_account.load_mut()?;

    // Bankruptcy and `transfer_to_new_account` both set ACCOUNT_DISABLED; transfers also set
    // `migrated_to`, except the earliest ones, which left no balances to purge. `has_been_bankrupted`
    // isn't used: older bankruptcies never set it.
    check!(
        marginfi_account.get_flag(ACCOUNT_DISABLED)
            && marginfi_account.migrated_to == Pubkey::default(),
        MarginfiError::IllegalAction,
        "Only bankrupted accounts can be closed with this instruction"
    );
    check!(
        !marginfi_account.get_flag(
            ACCOUNT_FROZEN
                | ACCOUNT_IN_FLASHLOAN
                | ACCOUNT_IN_RECEIVERSHIP
                | ACCOUNT_IN_RISK_ADMIN_LIQUIDATION
                | ACCOUNT_IN_DELEVERAGE
                | ACCOUNT_IN_ORDER_EXECUTION
                | ACCOUNT_IN_REBALANCE
        ),
        MarginfiError::IllegalAction,
        "Account is frozen or in a transient state"
    );
    check!(
        marginfi_account.liquidation_record == Pubkey::default(),
        MarginfiError::IllegalAction,
        "Account has a liquidation record"
    );
    check!(
        marginfi_account.active_orders == 0,
        MarginfiError::IllegalAction,
        "Close all active orders before closing account"
    );
    // Same rule as `admin_close_account`. Bankruptcy sets `last_update`, so this runs from then.
    let clock = Clock::get()?;
    let elapsed = clock
        .unix_timestamp
        .saturating_sub(marginfi_account.last_update as i64);
    check!(
        elapsed > 60 * SECONDS_PER_DAY,
        MarginfiError::IllegalAction,
        "Account was active within 60d"
    );

    let active_balance_count = marginfi_account
        .lending_account
        .get_active_balances_iter()
        .count();
    check!(
        ctx.remaining_accounts.len() >= active_balance_count,
        MarginfiError::InvalidBankAccount,
        "Expected one bank per active balance"
    );
    let (bank_ais, mut seize_ais) = ctx.remaining_accounts.split_at(active_balance_count);

    let mut purged = Vec::with_capacity(active_balance_count);

    for (balance, bank_ai) in marginfi_account
        .lending_account
        .balances
        .iter_mut()
        .filter(|balance| balance.is_active())
        .zip(bank_ais)
    {
        check!(
            bank_ai.key == &balance.bank_pk,
            MarginfiError::InvalidBankAccount,
            "Banks must be passed in balance order"
        );
        let asset_shares: I80F48 = balance.asset_shares.into();
        let liability_shares: I80F48 = balance.liability_shares.into();

        // `lending_pool_close_bank` can close a bank while bankruptcy residue (uncounted dust) still
        // references it. Its totals were dust, so only the balance needs clearing.
        let (premium_written_off, debt_socialized, isolated_seized) = if bank_ai.data_is_empty() {
            check!(
                asset_shares.is_zero_with_tolerance(ZERO_AMOUNT_THRESHOLD)
                    && liability_shares.is_zero_with_tolerance(ZERO_AMOUNT_THRESHOLD),
                MarginfiError::InvalidBankAccount
            );
            balance.close()?;
            (I80F48::ZERO, I80F48::ZERO, 0)
        } else {
            let bank_loader = AccountLoader::<Bank>::try_from(bank_ai)?;
            let mut bank = bank_loader.load_mut()?;
            check!(bank.group == group_key, MarginfiError::InvalidGroup);
            bank.accrue_interest(
                clock.unix_timestamp,
                &group,
                #[cfg(not(feature = "client"))]
                bank_ai.key(),
            )?;

            // Seize when at least one native unit would move; less is purged like other dust.
            if bank.config.risk_tier == RiskTier::Isolated
                && bank.get_asset_amount(asset_shares)? >= I80F48::ONE
            {
                // A regular withdraw (shares, counts, sub-token remainder to insurance), paid to
                // the global fee wallet.
                let (amount, _) = BankAccountWrapper {
                    balance,
                    bank: &mut bank,
                }
                .withdraw_all(false)?;
                seize_isolated_deposit(
                    &bank,
                    bank_ai.key(),
                    amount,
                    &mut seize_ais,
                    &group.fee_state_cache.global_fee_wallet,
                )?;
                bank.update_bank_cache(&group)?;
                (I80F48::ZERO, I80F48::ZERO, amount)
            } else {
                // Socialize the exact debt as bankruptcy does past insurance, so deposits stay
                // backed by the vault plus the remaining debt.
                let bad_debt = bank.get_liability_amount(liability_shares)?;
                if bad_debt > I80F48::ZERO && bank.socialize_loss(bad_debt)? {
                    msg!("bank had debt exceeding liabilities and has been killed");
                    bank.config.operational_state = BankOperationalState::KilledByBankruptcy;
                }

                let mut bank_account = BankAccountWrapper {
                    balance,
                    bank: &mut bank,
                };
                // As in bankruptcy: accrue the premium up to now before writing it off.
                bank_account.claim_premium()?;
                let premium = bank_account.write_off_premium()?;
                bank_account.close_balance_internal(false, I80F48::ZERO)?;
                // The deposit's tokens stay in the vault, so its shares stay in the totals (else
                // utilization would count them as lent out) and are tracked as destroyed instead.
                bank.change_asset_shares(asset_shares, true)?;
                bank.destroyed_asset_shares = I80F48::from(bank.destroyed_asset_shares)
                    .checked_add(asset_shares)
                    .ok_or_else(math_error!())?
                    .into();
                bank.update_bank_cache(&group)?;
                (premium, bad_debt, 0)
            }
        };

        purged.push(PurgedBalance {
            bank: bank_ai.key(),
            asset_shares: asset_shares.to_num::<f64>(),
            liability_shares: liability_shares.to_num::<f64>(),
            premium_written_off: premium_written_off.to_num::<f64>(),
            debt_socialized: debt_socialized.to_num::<f64>(),
            isolated_seized,
        });
    }
    check!(
        seize_ais.is_empty(),
        MarginfiError::InvalidBankAccount,
        "Unexpected remaining accounts"
    );

    let fee_pool_swept = ctx.accounts.rebalance_fee_pool.lamports();
    pay_from_fee_pool(
        &ctx.accounts.rebalance_fee_pool,
        &ctx.accounts.global_fee_wallet.to_account_info(),
        &ctx.accounts.system_program,
        &ctx.accounts.marginfi_account.key(),
        ctx.bumps.rebalance_fee_pool,
        fee_pool_swept,
    )?;

    emit!(AdminCloseBankruptAccountEvent {
        header: AccountEventHeader {
            signer: Some(ctx.accounts.risk_admin.key()),
            marginfi_account: ctx.accounts.marginfi_account.key(),
            marginfi_account_authority: marginfi_account.authority,
            marginfi_group: group_key,
        },
        global_fee_wallet: ctx.accounts.global_fee_wallet.key(),
        fee_pool_swept,
        balances: purged,
    });

    Ok(())
}

/// Transfer `amount` of a seized isolated deposit from the bank's liquidity vault to the global fee
/// wallet's ATA, taking this deposit's accounts off the front of `seize_ais`.
fn seize_isolated_deposit<'info>(
    bank: &Bank,
    bank_key: Pubkey,
    amount: u64,
    seize_ais: &mut &'info [AccountInfo<'info>],
    global_fee_wallet: &Pubkey,
) -> MarginfiResult {
    check!(
        is_marginfi_asset_tag(bank.config.asset_tag),
        MarginfiError::WrongAssetTagForStandardInstructions,
        "Isolated deposits in integration banks can't be seized"
    );
    let [liquidity_vault, vault_authority, fee_ata, token_program, rest @ ..] = *seize_ais else {
        return err!(MarginfiError::InvalidBankAccount);
    };
    *seize_ais = rest;

    let expected_token_program = if bank.get_flag(IS_T22) {
        anchor_spl::token_2022::ID
    } else {
        anchor_spl::token::ID
    };
    let expected_vault_authority = Pubkey::create_program_address(
        &[
            LIQUIDITY_VAULT_AUTHORITY_SEED.as_bytes(),
            bank_key.as_ref(),
            &[bank.liquidity_vault_authority_bump],
        ],
        &crate::ID,
    )
    .map_err(|_| MarginfiError::InvalidBankAccount)?;
    check!(
        *liquidity_vault.key == bank.liquidity_vault
            && *vault_authority.key == expected_vault_authority
            && *token_program.key == expected_token_program,
        MarginfiError::InvalidBankAccount,
        "Bad seize accounts"
    );
    check!(
        *fee_ata.key
            == get_associated_token_address_with_program_id(
                global_fee_wallet,
                &bank.mint,
                token_program.key,
            ),
        MarginfiError::InvalidFeeAta
    );
    let maybe_mint = utils::maybe_take_bank_mint(seize_ais, bank, token_program.key)?;

    bank.withdraw_spl_transfer(
        amount,
        liquidity_vault.clone(),
        fee_ata.clone(),
        vault_authority.clone(),
        maybe_mint.as_ref(),
        token_program.clone(),
        bank_signer!(
            BankVaultType::Liquidity,
            bank_key,
            bank.liquidity_vault_authority_bump
        ),
        &[],
    )
}

#[derive(Accounts)]
pub struct AdminCloseBankruptAccount<'info> {
    #[account(has_one = risk_admin @ MarginfiError::Unauthorized)]
    pub group: AccountLoader<'info, MarginfiGroup>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        close = global_fee_wallet
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,

    pub risk_admin: Signer<'info>,

    /// CHECK: Validated against group fee state cache
    #[account(
        mut,
        constraint = global_fee_wallet.key() == group.load()?.fee_state_cache.global_fee_wallet
            @ MarginfiError::InvalidGlobalFeeWallet
    )]
    pub global_fee_wallet: UncheckedAccount<'info>,

    #[account(
        mut,
        seeds = [REBALANCE_FEE_POOL_SEED.as_bytes(), marginfi_account.key().as_ref()],
        bump,
    )]
    pub rebalance_fee_pool: SystemAccount<'info>,

    pub system_program: Program<'info, System>,

    /// CHECK: instruction sysvar
    #[account(address = solana_instructions_sysvar::id())]
    pub instruction_sysvar: UncheckedAccount<'info>,
}
