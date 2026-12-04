use crate::{
    check,
    events::{AccountEventHeader, LendingAccountTransferPositionEvent},
    math_error,
    prelude::*,
    state::{
        bank::BankImpl,
        marginfi_account::{
            account_not_frozen_for_authority, check_can_receive_position,
            check_health_and_refresh_premium, check_no_opposite_side,
            check_position_transfer_state, deposit_is_halt_safe, is_signer_authorized,
            takes_unsolicited_deposit, BankAccountWrapper, LendingAccountImpl, MarginfiAccountImpl,
        },
        marginfi_group::MarginfiGroupImpl,
    },
    utils::{
        charge_position_transfer, fetch_unbiased_price_for_bank_cache, validate_asset_tags,
        validate_bank_state, InstructionKind,
    },
};
use anchor_lang::prelude::*;
use anchor_lang::solana_program::clock::Clock;
use fixed::types::I80F48;
use marginfi_type_crate::{
    constants::{FEE_STATE_SEED, TOKENLESS_REPAYMENTS_ALLOWED},
    types::{
        is_marginfi_asset_tag, BalanceSide, Bank, FeeState, MarginfiAccount, MarginfiGroup,
        RiskTier,
    },
};

/// Moves `transfer_amount` of the source's deposit in `bank` to the destination. The destination
/// must hold no debt in the bank. Remaining accounts: the source's observation set.
pub fn lending_account_transfer_asset_position<'info>(
    ctx: Context<'info, LendingAccountTransferPosition<'info>>,
    transfer_amount: u64,
) -> MarginfiResult {
    transfer_position(ctx, transfer_amount, BalanceSide::Assets)
}

/// Moves `transfer_amount` of the source's debt in `bank` to the destination, or all of it on an
/// over-ask. Remaining accounts: the destination's observation set, including `bank`.
pub fn lending_account_transfer_liability_position<'info>(
    ctx: Context<'info, LendingAccountTransferPosition<'info>>,
    transfer_amount: u64,
) -> MarginfiResult {
    transfer_position(ctx, transfer_amount, BalanceSide::Liabilities)
}

/// Moves exact shares on `side` from the source to the destination. Bank share totals stay
/// unchanged.
fn transfer_position<'info>(
    ctx: Context<'info, LendingAccountTransferPosition<'info>>,
    transfer_amount: u64,
    side: BalanceSide,
) -> MarginfiResult {
    let is_liability = side == BalanceSide::Liabilities;
    check!(
        ctx.accounts.source_marginfi_account.key()
            != ctx.accounts.destination_marginfi_account.key(),
        MarginfiError::PositionTransferIdenticalAccounts
    );
    check!(
        transfer_amount > 0,
        MarginfiError::InvalidPositionTransferAmount
    );

    let clock = Clock::get()?;
    let bank_key = ctx.accounts.bank.key();
    let mut source_account = ctx.accounts.source_marginfi_account.load_mut()?;
    let mut destination_account = ctx.accounts.destination_marginfi_account.load_mut()?;
    let group = ctx.accounts.group.load()?;

    check_position_transfer_state(&source_account)?;
    check_position_transfer_state(&destination_account)?;
    check_can_receive_position(&destination_account, false)?;

    let source_balance = source_account
        .lending_account
        .get_balance(&bank_key)
        .ok_or(MarginfiError::LendingAccountBalanceNotFound)?;
    let source_shares: I80F48 = match (side, source_balance.get_side()) {
        (BalanceSide::Assets, Some(BalanceSide::Assets)) => source_balance.asset_shares.into(),
        (BalanceSide::Liabilities, Some(BalanceSide::Liabilities)) => {
            source_balance.liability_shares.into()
        }
        (BalanceSide::Assets, _) => return err!(MarginfiError::NoAssetFound),
        (BalanceSide::Liabilities, _) => return err!(MarginfiError::NoLiabilityFound),
    };
    check_no_opposite_side(&destination_account, &bank_key, side)?;
    if is_liability || !takes_unsolicited_deposit(&destination_account, &bank_key) {
        let destination_signer = ctx.accounts.destination_authority.as_ref().map(|s| s.key());
        let receiver_consents = destination_account.authority == ctx.accounts.authority.key()
            || destination_signer == Some(destination_account.authority);
        check!(
            receiver_consents,
            MarginfiError::PositionTransferConsentRequired
        );
    }

    let (amount, share_amount, carried_premium, position_transfer_fee, bank_mint) = {
        let mut bank = ctx.accounts.bank.load_mut()?;

        validate_asset_tags(&bank, &destination_account)?;
        let halt_safe = !is_liability
            && !source_account.lending_account.has_liabilities()
            && deposit_is_halt_safe(&destination_account, &bank_key);
        validate_bank_state(
            &bank,
            InstructionKind::FailsIfPausedOrReduceState,
            halt_safe,
        )?;

        let amount = I80F48::from_num(transfer_amount);
        let position_transfer_fee = charge_position_transfer(
            &*ctx.accounts.fee_state.load()?,
            &group,
            &bank_key,
            &bank,
            &clock,
            ctx.remaining_accounts,
            amount,
            ctx.accounts.fee_payer.to_account_info(),
            ctx.accounts.global_fee_wallet.to_account_info(),
            &ctx.accounts.system_program,
        )?;

        bank.accrue_interest(
            clock.unix_timestamp,
            &group,
            #[cfg(not(feature = "client"))]
            bank_key,
        )?;
        // A debt move is capped at the debt itself, so an over-ask moves all of it as interest accrues.
        let (amount, share_amount) = if is_liability {
            let debt = bank.get_liability_amount(source_shares)?;
            if amount >= debt {
                (debt, source_shares)
            } else {
                (amount, bank.get_liability_shares(amount)?)
            }
        } else {
            check!(
                bank.get_asset_amount(source_shares)? >= amount,
                MarginfiError::PositionTransferInsufficientFunds
            );
            (amount, bank.get_asset_shares(amount)?)
        };

        // Emptying a debt writes its premium receivable off, so it is read first and moved with an
        // emptied source.
        let mut carried_premium = I80F48::ZERO;
        {
            let mut source_position = BankAccountWrapper::find(
                &bank_key,
                &mut bank,
                &mut source_account.lending_account,
            )?;
            if is_liability {
                source_position.claim_premium()?;
                let receivable: I80F48 = source_position.balance.premium_outstanding.into();
                source_position.transfer_shares(side, -share_amount)?;
                if source_position.balance.is_empty(BalanceSide::Liabilities) {
                    carried_premium = receivable;
                }
            } else {
                source_position.transfer_shares(side, -share_amount)?;
            }
        }
        {
            let mut destination_position = BankAccountWrapper::find_or_create(
                &bank_key,
                &mut bank,
                &mut destination_account.lending_account,
            )?;
            destination_position.transfer_shares(side, share_amount)?;
            if is_liability {
                destination_position.balance.premium_outstanding =
                    I80F48::from(destination_position.balance.premium_outstanding)
                        .checked_add(carried_premium)
                        .ok_or_else(math_error!())?
                        .into();
            }
        }
        if is_liability && bank.config.risk_tier == RiskTier::Isolated {
            destination_account.indexer_flags.has_isolated = 1;
        }

        for account in [&mut *source_account, &mut *destination_account] {
            account.last_update = clock.unix_timestamp as u64;
            account.lending_account.sort_balances();
            account.sync_indexer_flags();
        }
        bank.update_bank_cache(&group)?;
        (
            amount,
            share_amount,
            carried_premium,
            position_transfer_fee,
            bank.mint,
        )
    };

    // Only the account taking on risk is checked: the destination of a debt, as with borrow, or the
    // source of collateral, as with withdraw.
    if is_liability {
        check_health_and_refresh_premium(
            &mut destination_account,
            &group,
            ctx.remaining_accounts,
            &clock,
            true,
            true,
            false,
        )?;
    } else {
        let source_carries_risk = source_account.lending_account.has_liabilities();
        check_health_and_refresh_premium(
            &mut source_account,
            &group,
            ctx.remaining_accounts,
            &clock,
            source_carries_risk,
            false,
            true,
        )?;
    }

    let maybe_price = fetch_unbiased_price_for_bank_cache(
        &bank_key,
        &*ctx.accounts.bank.load()?,
        &clock,
        ctx.remaining_accounts,
    )
    .ok();
    ctx.accounts
        .bank
        .load_mut()?
        .update_cache_price(maybe_price)?;

    emit!(LendingAccountTransferPositionEvent {
        header: AccountEventHeader {
            signer: Some(ctx.accounts.authority.key()),
            marginfi_account: ctx.accounts.source_marginfi_account.key(),
            marginfi_account_authority: source_account.authority,
            marginfi_group: source_account.group,
        },
        source_account: ctx.accounts.source_marginfi_account.key(),
        source_account_authority: source_account.authority,
        destination_account: ctx.accounts.destination_marginfi_account.key(),
        destination_account_authority: destination_account.authority,
        bank: bank_key,
        mint: bank_mint,
        is_liability,
        transfer_amount: amount.checked_to_num().ok_or_else(math_error!())?,
        transfer_share_amount: share_amount.into(),
        premium_carried: carried_premium.into(),
        protocol_fee_lamports: position_transfer_fee,
    });

    Ok(())
}

#[derive(Accounts)]
pub struct LendingAccountTransferPosition<'info> {
    #[account(
        constraint = !group.load()?.is_protocol_paused() @ MarginfiError::ProtocolPaused
    )]
    pub group: AccountLoader<'info, MarginfiGroup>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = {
            let a = source_marginfi_account.load()?;
            account_not_frozen_for_authority(&a, authority.key())
        } @ MarginfiError::AccountFrozen,
        constraint = {
            let a = source_marginfi_account.load()?;
            let g = group.load()?;
            is_signer_authorized(&a, g.governance_admin, authority.key(), false, false, false)
        } @ MarginfiError::Unauthorized
    )]
    pub source_marginfi_account: AccountLoader<'info, MarginfiAccount>,

    #[account(mut, has_one = group @ MarginfiError::InvalidGroup)]
    pub destination_marginfi_account: AccountLoader<'info, MarginfiAccount>,

    pub authority: Signer<'info>,

    /// Signs to consent to receiving debt or a new position.
    pub destination_authority: Option<Signer<'info>>,

    #[account(mut)]
    pub fee_payer: Signer<'info>,

    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = is_marginfi_asset_tag(bank.load()?.config.asset_tag)
            @ MarginfiError::WrongAssetTagForStandardInstructions,
        constraint = !bank.load()?.get_flag(TOKENLESS_REPAYMENTS_ALLOWED)
            @ MarginfiError::BankReduceOnly,
    )]
    pub bank: AccountLoader<'info, Bank>,

    /// CHECK: validated against `group.fee_state_cache.global_fee_wallet` in the handler.
    #[account(mut)]
    pub global_fee_wallet: UncheckedAccount<'info>,

    #[account(
        seeds = [FEE_STATE_SEED.as_bytes()],
        bump,
    )]
    pub fee_state: AccountLoader<'info, FeeState>,

    pub system_program: Program<'info, System>,
}
