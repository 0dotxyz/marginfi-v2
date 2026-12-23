//! Persistent same-mint auto-rebalance orders. A keeper relocates positions across banks of the
//! SAME mint within an allowlisted venue set (many source and many destination banks in a single
//! execution, up to `MAX_REBALANCE_MOVES` declared moves) via a `start_rebalance`..`end_rebalance`
//! sandwich that reuses the existing per-venue withdraw/deposit instructions. The order is NOT
//! consumed on execution; it persists until cancelled.
//!
//! On-chain guarantees: every referenced bank holds the order's mint and is in the allowed set; each
//! move's destination, priced with every declared deposit into it counted, beats the move's source
//! by `min_improvement` before the legs run and still does after they land; no other referenced
//! bank with deposit capacity, measured as the tighter of the bank's own limit and its venue's,
//! would pay the move's tokens more, counting that bank's own declared inflow; a bank is either a
//! source or a destination within one execution; an order-tagged balance moves whole, alone, into
//! a bank the account holds nothing in, and its tag follows it; the total tokens moved are capped
//! by the order's `amount` budget (uncapped when the order is unlimited); token principal is
//! conserved per bank up to a small dust tolerance; every withdraw/deposit leg acts on the
//! rebalanced account and one of the referenced banks; the non-referenced balance set is
//! unchanged, neither altered nor added to; the account stays healthy at the maintenance
//! requirement if it borrows; and a per-order cooldown. A bank whose state refuses the deposit has
//! no deposit capacity. A listed bank whose venue is in an emergency takes no part. The tip pays
//! for the share of the position the keeper moved, and what the account holds in such a bank is
//! part of that position.
//!
//! Supports native, Kamino, Drift, and JupLend legs; Solend banks are rate-visible but have no move
//! legs and are rejected up front. Referenced banks arrive as a deduped, indexed stream in the
//! remaining accounts, each block being the bank, then the venue accounts its rate needs, then its
//! oracles. Every venue account is bound to the bank's own state. `settle_rebalance_tip` reads only
//! yield indices and so omits the reward accounts.
//!
//! A tipped execution escrows the tip in the record until `settle_rebalance_tip`; an untipped one
//! closes the record at `end_rebalance`. The record's lifetime is independent of the order's and
//! the account's.
//!
//! Residual risk (accepted): the sandwich restricts in-transaction rate manipulation, trusting any
//! transfer hook on the listed order mint. A Jito bundle can spike a destination's utilization-derived
//! rate in a PRIOR transaction, pass both rate gates, and unwind afterwards, so the move itself can be
//! induced. Settlement compares venue yield indices from the move until settlement, paying the tip if
//! the destination out-yielded the source. This comparison does not track later position moves.

use super::{check_order_close_state, load_marginfi_account_unless_closed};
use crate::{
    check, check_eq,
    events::{
        AccountEventHeader, KeeperCloseRebalanceOrderEvent,
        MarginfiAccountCloseRebalanceOrderEvent, MarginfiAccountPlaceRebalanceOrderEvent,
        MarginfiAccountUpdateRebalanceOrderEvent, RebalanceExecutedEvent,
        RebalanceFeePoolTopUpEvent, RebalanceFeePoolWithdrawEvent, RebalanceTipSettledEvent,
    },
    ix_utils::{
        get_discrim_hash, validate_not_cpi_by_stack_height, validate_rebalance_instructions,
        Hashable,
    },
    math_error,
    prelude::*,
    state::marginfi_account::run_cb_price_gate_skip_zero_weight,
    state::{
        bank::BankImpl,
        marginfi_account::{
            account_not_frozen_for_authority, calc_value, check_account_maint_health,
            commit_health_cache, deposit_is_halt_safe, get_remaining_accounts_per_bank,
            LendingAccountImpl, MarginfiAccountImpl,
        },
        marginfi_group::MarginfiGroupImpl,
        premium::{MarginfiAccountPremiumImpl, PremiumScratch},
        price::OraclePriceFeedAdapter,
        rate::{
            deposit_capacity_of, rate_at, rate_of, venue_in_emergency, venue_stored_multiplier,
            NativeRateModel, RewardsAccounts,
        },
        rebalance::{RebalanceOrderImpl, RebalanceRecordImpl},
    },
    utils::is_integration_asset_tag,
};
use anchor_lang::{
    prelude::*,
    solana_program::{
        program::{invoke, invoke_signed},
        system_instruction,
    },
};
use anchor_spl::token_interface::Mint;
use bytemuck::Zeroable;
use fixed::types::I80F48;
use marginfi_type_crate::{
    constants::{
        ASSET_TAG_JUPLEND, ASSET_TAG_KAMINO, ASSET_TAG_SOLEND, EXP_10_I80F48,
        REBALANCE_DEFAULT_COOLDOWN_SECONDS, REBALANCE_DEFAULT_MIN_IMPROVEMENT,
        REBALANCE_FEE_POOL_SEED, REBALANCE_ORDER_SEED, REBALANCE_RECORD_SEED,
        REBALANCE_SETTLE_DELAY_MAX_SECONDS, REBALANCE_SETTLE_DELAY_MIN_SECONDS,
    },
    pdas::derive_juplend_rate_model,
    types::{
        BalanceSide, Bank, HealthCache, MarginfiAccount, MarginfiGroup, OraclePriceType,
        RebalanceMove, RebalanceOrder, RebalanceRecord, RebalanceRefBank, WrappedI80F48,
        ACCOUNT_DISABLED, ACCOUNT_IN_ORDER_EXECUTION, ACCOUNT_IN_REBALANCE, MAX_REBALANCE_BANKS,
        MAX_REBALANCE_MOVES, ORDER_BLOCKING_FLAGS,
    },
};

/// The bank's venue exchange-rate multiplier at `clock` (Kamino cToken rate, Drift cumulative
/// interest, JupLend exchange price; 1 for native banks), read from its configured oracle/venue
/// accounts. The spot price itself is discarded, but reading it applies the bank's staleness and
/// confidence gates, so every rebalance step blocks while the oracle is untrustworthy.
fn venue_multiplier<'info>(
    bank: &Bank,
    oracle_ais: &'info [AccountInfo<'info>],
    clock: &Clock,
) -> MarginfiResult<I80F48> {
    let (_, priced) = OraclePriceFeedAdapter::get_price_and_confidence_and_cache_of_type(
        bank,
        oracle_ais,
        clock,
        OraclePriceType::RealTime,
    )?;
    Ok(priced.price_multiplier)
}

/// Underlying-token amount (whole-token UI units) of a raw native token amount in `bank`:
/// `native × venue_multiplier`, EXCLUDING the oracle price. Every referenced bank holds the SAME mint,
/// so conservation is proven on token principal, not USD value. This is immune to per-bank oracle
/// divergence: a keeper cannot skim tokens by moving them between same-mint banks whose oracles
/// disagree, because price never enters the count. The oracle price is used only by the health check.
fn underlying_of(amount_native: I80F48, bank: &Bank, multiplier: I80F48) -> MarginfiResult<I80F48> {
    calc_value(amount_native, multiplier, bank.get_balance_decimals(), None)
}

/// Monotonic per-share yield index for `bank`: `asset_share_value` times the venue exchange-rate
/// multiplier, excluding the oracle spot price. Native banks accrue via `asset_share_value`
/// (multiplier 1); integration banks accrue via the venue multiplier (Kamino cToken rate, Drift
/// cumulative interest, JupLend exchange price), all monotonic. The growth of this index over a
/// window is the realized supply yield a depositor earned, which `settle_rebalance_tip` compares
/// across banks. Because it is an accrued integral, not a spot rate, a single-tx rate spike cannot
/// move it.
fn yield_index_of(bank: &Bank, multiplier: I80F48) -> MarginfiResult<I80F48> {
    Ok(I80F48::from(bank.asset_share_value)
        .checked_mul(multiplier)
        .ok_or_else(math_error!())?)
}

/// A whole-token UI amount as raw native units of the mint, the form venue rate models take. Inverse
/// of the scaling `underlying_of` applies.
fn to_native(mint_decimals: u8, amount: I80F48) -> MarginfiResult<u64> {
    amount
        .checked_mul(EXP_10_I80F48[mint_decimals as usize])
        .ok_or_else(math_error!())?
        .checked_to_num::<u64>()
        .ok_or_else(math_error!())
        .map_err(Into::into)
}

/// Underlying-token amount (whole-token UI units) of the user's asset position in `bank`. Returns 0 if
/// the user holds no balance there (e.g. the source balance after a full move).
fn bank_underlying(
    account: &MarginfiAccount,
    bank_key: &Pubkey,
    bank: &Bank,
    multiplier: I80F48,
) -> MarginfiResult<I80F48> {
    let balance = match account.lending_account.get_balance(bank_key) {
        Some(b) => b,
        None => return Ok(I80F48::ZERO),
    };
    let amount = bank.get_asset_amount(balance.asset_shares.into())?;
    underlying_of(amount, bank, multiplier)
}

/// Validates an order's allowlist: the account must deposit into one of `banks` (so a later empty
/// state is an exit, not a pre-deposit gap) and owe into none, since a borrowed bank cannot receive.
fn validate_allowlist_positions(account: &MarginfiAccount, banks: &[Pubkey]) -> MarginfiResult {
    let (mut has_deposit, mut has_liability) = (false, false);
    for balance in account.lending_account.balances.iter() {
        if !balance.is_active() || !banks.contains(&balance.bank_pk) {
            continue;
        }
        match balance.get_side() {
            Some(BalanceSide::Assets) => has_deposit = true,
            Some(BalanceSide::Liabilities) => has_liability = true,
            None => {}
        }
    }
    check!(has_deposit, MarginfiError::RebalanceNoAllowlistPosition);
    check!(!has_liability, MarginfiError::RebalanceAllowlistLiability);
    Ok(())
}

pub fn place_rebalance_order(
    ctx: Context<PlaceRebalanceOrder>,
    allowed_banks: Vec<Pubkey>,
    min_improvement: Option<WrappedI80F48>,
    cooldown_seconds: Option<u64>,
    amount: Option<u64>,
    keeper_tip: Option<u64>,
) -> MarginfiResult {
    validate_not_cpi_by_stack_height()?;
    // User-owned policy with sensible defaults: 5% min improvement, 24h cooldown, no budget cap,
    // no keeper tip.
    let min_improvement =
        min_improvement.unwrap_or_else(|| WrappedI80F48::from(REBALANCE_DEFAULT_MIN_IMPROVEMENT));
    let cooldown_seconds = cooldown_seconds.unwrap_or(REBALANCE_DEFAULT_COOLDOWN_SECONDS);
    let amount = amount.unwrap_or(0);
    let keeper_tip = keeper_tip.unwrap_or(0);

    let mut account = ctx.accounts.marginfi_account.load_mut()?;
    validate_allowlist_positions(&account, &allowed_banks)?;
    {
        let mut order = ctx.accounts.rebalance_order.load_init()?;
        order.initialize(
            ctx.accounts.marginfi_account.key(),
            ctx.accounts.authority.key(),
            ctx.accounts.mint.key(),
            &allowed_banks,
            min_improvement,
            cooldown_seconds,
            amount,
            keeper_tip,
            ctx.bumps.rebalance_order,
        )?;
    }
    account.increment_active_orders()?;

    emit!(MarginfiAccountPlaceRebalanceOrderEvent {
        header: AccountEventHeader {
            signer: Some(ctx.accounts.authority.key()),
            marginfi_account: ctx.accounts.marginfi_account.key(),
            marginfi_account_authority: account.authority,
            marginfi_group: account.group,
        },
        rebalance_order: ctx.accounts.rebalance_order.key(),
        mint: ctx.accounts.mint.key(),
        allowed_banks,
        min_improvement,
        cooldown_seconds,
        amount,
        keeper_tip,
    });
    Ok(())
}

#[derive(Accounts)]
pub struct PlaceRebalanceOrder<'info> {
    #[account(
        constraint = !group.load()?.is_protocol_paused() @ MarginfiError::ProtocolPaused
    )]
    pub group: AccountLoader<'info, MarginfiGroup>,
    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        has_one = authority @ MarginfiError::Unauthorized,
        constraint = !marginfi_account.load()?.get_flag(
            ORDER_BLOCKING_FLAGS | ACCOUNT_IN_ORDER_EXECUTION | ACCOUNT_IN_REBALANCE
        ) @ MarginfiError::UnexpectedOrderExecutionState,
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,
    pub authority: Signer<'info>,
    pub mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(
        init,
        payer = fee_payer,
        space = 8 + RebalanceOrder::LEN,
        seeds = [
            REBALANCE_ORDER_SEED.as_bytes(),
            marginfi_account.key().as_ref(),
            mint.key().as_ref(),
        ],
        bump,
    )]
    pub rebalance_order: AccountLoader<'info, RebalanceOrder>,
    #[account(mut)]
    pub fee_payer: Signer<'info>,
    pub system_program: Program<'info, System>,
}

/// Close a rebalance order. The account authority may close their own order at any time (except
/// mid-operation, see `check_order_close_state`, or while the account is frozen). Permissionlessly, anyone may close a stale order once it can no longer act: the
/// account was closed or disabled, or it holds no position in any allowed venue. Rent goes to
/// `fee_recipient`.
pub fn close_rebalance_order(ctx: Context<CloseRebalanceOrder>) -> MarginfiResult {
    validate_not_cpi_by_stack_height()?;
    let order = ctx.accounts.rebalance_order.load()?;
    let marginfi_account_info = ctx.accounts.marginfi_account.to_account_info();
    let signer = ctx.accounts.authority.as_ref().map(|a| a.key());

    let (authority_pk, group_pk, by_authority) =
        match load_marginfi_account_unless_closed(&marginfi_account_info)? {
            // The account is gone: the order is dead and anyone may reclaim it.
            None => (Pubkey::default(), Pubkey::default(), false),
            Some(mut marginfi_account) => {
                check_order_close_state(&marginfi_account)?;
                // The authority may close their own order anytime (unless the account is frozen);
                // anyone else may close it only once the account is disabled or holds no position
                // in any allowed venue.
                let by_authority = signer == Some(marginfi_account.authority);
                if let Some(signer) = signer {
                    check!(
                        account_not_frozen_for_authority(&marginfi_account, signer),
                        MarginfiError::AccountFrozen
                    );
                }
                let allowed = &order.allowed_banks[..order.allowed_bank_count as usize];
                let has_allowed_position = marginfi_account
                    .lending_account
                    .balances
                    .iter()
                    .any(|b| b.is_active() && allowed.contains(&b.bank_pk));
                check!(
                    by_authority
                        || !has_allowed_position
                        || marginfi_account.get_flag(ACCOUNT_DISABLED),
                    MarginfiError::LiquidatorOrderCloseNotAllowed
                );
                marginfi_account.decrement_active_orders()?;
                (
                    marginfi_account.authority,
                    marginfi_account.group,
                    by_authority,
                )
            }
        };

    let header = AccountEventHeader {
        signer: if by_authority { signer } else { None },
        marginfi_account: marginfi_account_info.key(),
        marginfi_account_authority: authority_pk,
        marginfi_group: group_pk,
    };
    let rebalance_order = ctx.accounts.rebalance_order.key();
    if by_authority {
        emit!(MarginfiAccountCloseRebalanceOrderEvent {
            header,
            rebalance_order,
        });
    } else {
        emit!(KeeperCloseRebalanceOrderEvent {
            header,
            rebalance_order,
        });
    }
    Ok(())
}

#[derive(Accounts)]
pub struct CloseRebalanceOrder<'info> {
    /// CHECK: unchecked so the ix works even when the marginfi account was closed; ownership and type
    /// are validated in the handler.
    #[account(mut)]
    pub marginfi_account: UncheckedAccount<'info>,
    /// Signs to close an order that still holds a position; omitted for the permissionless close of a
    /// dead order.
    pub authority: Option<Signer<'info>>,
    /// CHECK: no checks; receives the order's rent.
    #[account(mut)]
    pub fee_recipient: UncheckedAccount<'info>,
    #[account(
        mut,
        has_one = marginfi_account @ MarginfiError::Unauthorized,
        close = fee_recipient
    )]
    pub rebalance_order: AccountLoader<'info, RebalanceOrder>,
}

/// Modify an existing order's policy in place: venue allowlist, min improvement, cooldown, amount
/// budget, and/or keeper tip. `None` fields are left unchanged.
pub fn update_rebalance_order(
    ctx: Context<UpdateRebalanceOrder>,
    allowed_banks: Option<Vec<Pubkey>>,
    min_improvement: Option<WrappedI80F48>,
    cooldown_seconds: Option<u64>,
    amount: Option<u64>,
    keeper_tip: Option<u64>,
) -> MarginfiResult {
    validate_not_cpi_by_stack_height()?;
    let account = ctx.accounts.marginfi_account.load()?;
    check!(
        !account.get_flag(ACCOUNT_IN_REBALANCE),
        MarginfiError::IllegalAction
    );

    let (allowed, min_imp, cooldown, amount, tip) = {
        let mut order = ctx.accounts.rebalance_order.load_mut()?;
        if let Some(banks) = allowed_banks {
            validate_allowlist_positions(&account, &banks)?;
            order.set_allowed_banks(&banks)?;
        }
        if let Some(mi) = min_improvement {
            check!(
                I80F48::from(mi) >= I80F48::ZERO,
                MarginfiError::RebalanceInvalidMinImprovement
            );
            order.min_improvement = mi;
        }
        if let Some(cs) = cooldown_seconds {
            order.cooldown_seconds = cs;
        }
        if let Some(a) = amount {
            order.amount = a;
        }
        if let Some(t) = keeper_tip {
            order.keeper_tip = t;
        }
        (
            order.allowed_banks[..order.allowed_bank_count as usize].to_vec(),
            order.min_improvement,
            order.cooldown_seconds,
            order.amount,
            order.keeper_tip,
        )
    };

    emit!(MarginfiAccountUpdateRebalanceOrderEvent {
        header: AccountEventHeader {
            signer: Some(ctx.accounts.authority.key()),
            marginfi_account: ctx.accounts.marginfi_account.key(),
            marginfi_account_authority: account.authority,
            marginfi_group: account.group,
        },
        rebalance_order: ctx.accounts.rebalance_order.key(),
        allowed_banks: allowed,
        min_improvement: min_imp,
        cooldown_seconds: cooldown,
        amount,
        keeper_tip: tip,
    });
    Ok(())
}

#[derive(Accounts)]
pub struct UpdateRebalanceOrder<'info> {
    #[account(
        has_one = authority @ MarginfiError::Unauthorized,
        constraint = {
            let a = marginfi_account.load()?;
            account_not_frozen_for_authority(&a, authority.key())
        } @ MarginfiError::AccountFrozen,
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,
    pub authority: Signer<'info>,
    #[account(
        mut,
        has_one = marginfi_account @ MarginfiError::Unauthorized,
        has_one = authority @ MarginfiError::Unauthorized,
    )]
    pub rebalance_order: AccountLoader<'info, RebalanceOrder>,
}

/// Transfer `amount` lamports out of a marginfi account's fee-pool PDA, which signs via its seeds.
/// No-op for a zero amount.
pub(crate) fn pay_from_fee_pool<'info>(
    fee_pool: &SystemAccount<'info>,
    to: &AccountInfo<'info>,
    system_program: &Program<'info, System>,
    marginfi_account: &Pubkey,
    bump: u8,
    amount: u64,
) -> MarginfiResult {
    if amount == 0 {
        return Ok(());
    }
    let ix = system_instruction::transfer(&fee_pool.key(), to.key, amount);
    invoke_signed(
        &ix,
        &[
            fee_pool.to_account_info(),
            to.clone(),
            system_program.to_account_info(),
        ],
        &[&[
            REBALANCE_FEE_POOL_SEED.as_bytes(),
            marginfi_account.as_ref(),
            &[bump],
        ]],
    )?;
    Ok(())
}

/// Fund an account's rebalance fee pool. Permissionless: anyone may top up any account's pool (the
/// authority, a keeper, or a third party), since the funds can only ever pay keeper tips or be
/// withdrawn by the account authority. The first top-up also seeds the pool's rent-exempt reserve, so
/// the pool is always rent-exempt and `amount` is the spendable tip budget added above the reserve.
pub fn top_up_rebalance_fee_pool(
    ctx: Context<TopUpRebalanceFeePool>,
    amount: u64,
) -> MarginfiResult {
    validate_not_cpi_by_stack_height()?;
    // Top the pool up to its rent-exempt reserve, then add `amount`. Seeding the shortfall (not just
    // when the balance is 0) means a dust transfer pre-sent to the PDA can't skip the reserve and
    // leave the pool rent-paying, which would zero out `spendable` and make it reap-eligible.
    let seed = Rent::get()?
        .minimum_balance(0)
        .saturating_sub(ctx.accounts.fee_pool.lamports());
    let transfer = amount.checked_add(seed).ok_or_else(math_error!())?;
    let ix = system_instruction::transfer(
        &ctx.accounts.payer.key(),
        &ctx.accounts.fee_pool.key(),
        transfer,
    );
    invoke(
        &ix,
        &[
            ctx.accounts.payer.to_account_info(),
            ctx.accounts.fee_pool.to_account_info(),
            ctx.accounts.system_program.to_account_info(),
        ],
    )?;
    let account = ctx.accounts.marginfi_account.load()?;
    emit!(RebalanceFeePoolTopUpEvent {
        header: AccountEventHeader {
            signer: Some(ctx.accounts.payer.key()),
            marginfi_account: ctx.accounts.marginfi_account.key(),
            marginfi_account_authority: account.authority,
            marginfi_group: account.group,
        },
        fee_pool: ctx.accounts.fee_pool.key(),
        amount,
        new_balance: ctx.accounts.fee_pool.lamports(),
    });
    Ok(())
}

#[derive(Accounts)]
pub struct TopUpRebalanceFeePool<'info> {
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,
    #[account(
        mut,
        seeds = [REBALANCE_FEE_POOL_SEED.as_bytes(), marginfi_account.key().as_ref()],
        bump,
    )]
    pub fee_pool: SystemAccount<'info>,
    #[account(mut)]
    pub payer: Signer<'info>,
    pub system_program: Program<'info, System>,
}

/// Withdraw lamports from an account's rebalance fee pool back to the authority. Caps at the pool
/// balance; only the account authority may withdraw. The pool is a rent-exempt system PDA, so a
/// withdrawal that would leave it rent-paying (0 < balance < exempt) instead closes it and returns
/// the full balance.
pub fn withdraw_rebalance_fee_pool(
    ctx: Context<WithdrawRebalanceFeePool>,
    amount: u64,
) -> MarginfiResult {
    validate_not_cpi_by_stack_height()?;
    let balance = ctx.accounts.fee_pool.lamports();
    let amount = amount.min(balance);
    let amount = if balance.saturating_sub(amount) < Rent::get()?.minimum_balance(0) {
        balance
    } else {
        amount
    };
    pay_from_fee_pool(
        &ctx.accounts.fee_pool,
        &ctx.accounts.destination.to_account_info(),
        &ctx.accounts.system_program,
        &ctx.accounts.marginfi_account.key(),
        ctx.bumps.fee_pool,
        amount,
    )?;
    let account = ctx.accounts.marginfi_account.load()?;
    emit!(RebalanceFeePoolWithdrawEvent {
        header: AccountEventHeader {
            signer: Some(ctx.accounts.authority.key()),
            marginfi_account: ctx.accounts.marginfi_account.key(),
            marginfi_account_authority: account.authority,
            marginfi_group: account.group,
        },
        fee_pool: ctx.accounts.fee_pool.key(),
        amount,
        new_balance: ctx.accounts.fee_pool.lamports(),
    });
    Ok(())
}

#[derive(Accounts)]
pub struct WithdrawRebalanceFeePool<'info> {
    #[account(
        has_one = authority @ MarginfiError::Unauthorized,
        constraint = {
            let a = marginfi_account.load()?;
            account_not_frozen_for_authority(&a, authority.key())
        } @ MarginfiError::AccountFrozen,
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,
    pub authority: Signer<'info>,
    #[account(
        mut,
        seeds = [REBALANCE_FEE_POOL_SEED.as_bytes(), marginfi_account.key().as_ref()],
        bump,
    )]
    pub fee_pool: SystemAccount<'info>,
    /// CHECK: recipient of the withdrawn lamports.
    #[account(mut)]
    pub destination: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

/// A bank parsed from the rebalance remaining-accounts stream, with its pricing accounts.
struct ParsedBank<'info> {
    key: Pubkey,
    loader: AccountLoader<'info, Bank>,
    token_reserve: Option<&'info AccountInfo<'info>>,
    rewards: RewardsAccounts<'info>,
    oracles: &'info [AccountInfo<'info>],
}

/// Parse the referenced-bank prefix of the rebalance remaining-accounts stream: exactly `bank_count`
/// blocks, each `[bank] [token_reserve (JupLend only)] [rewards] [oracles]`, deduped (each bank
/// appears once and moves reference it by index). Returns the parsed banks and the untouched tail
/// (empty for `start`; the post-move health observation set for `end`). JupLend's `RateModel` is
/// bound to the bank's mint and returned only `with_rate_model`; otherwise it is skipped.
fn parse_rebalance_banks<'info>(
    remaining: &'info [AccountInfo<'info>],
    group: &Pubkey,
    bank_count: usize,
    with_rewards: bool,
    with_rate_model: bool,
) -> MarginfiResult<(Vec<ParsedBank<'info>>, &'info [AccountInfo<'info>])> {
    let mut cursor = 0usize;
    let mut banks: Vec<ParsedBank> = Vec::with_capacity(bank_count);
    while banks.len() < bank_count {
        require_gt!(
            remaining.len(),
            cursor,
            MarginfiError::WrongNumberOfOracleAccounts
        );
        let bank_ai = &remaining[cursor];
        // Reject a bank appearing more than once: indices must be unambiguous.
        check!(
            !banks.iter().any(|b| b.key == bank_ai.key()),
            MarginfiError::SameAssetAndLiabilityBanks
        );
        let loader = AccountLoader::<Bank>::try_from(bank_ai)
            .map_err(|_| error!(MarginfiError::InvalidBankAccount))?;
        cursor += 1;
        let (tag, oracle_n, mint) = {
            let b = loader.load()?;
            require_keys_eq!(b.group, *group, MarginfiError::InvalidGroup);
            (
                b.config.asset_tag,
                get_remaining_accounts_per_bank(&b)?.saturating_sub(1),
                b.mint,
            )
        };
        // Venue extras precede the oracles: JupLend's `TokenReserve`, then the accounts each venue
        // needs to price a deposit and its emissions (omitted when only yield indices are read).
        let take = |cursor: &mut usize| -> MarginfiResult<&'info AccountInfo<'info>> {
            require_gt!(
                remaining.len(),
                *cursor,
                MarginfiError::WrongNumberOfOracleAccounts
            );
            let ai = &remaining[*cursor];
            *cursor += 1;
            Ok(ai)
        };
        let token_reserve = if tag == ASSET_TAG_JUPLEND {
            Some(take(&mut cursor)?)
        } else {
            None
        };
        let rewards = if with_rewards {
            match tag {
                ASSET_TAG_KAMINO => RewardsAccounts {
                    lending_market: Some(take(&mut cursor)?),
                    ..Default::default()
                },
                ASSET_TAG_JUPLEND => {
                    let rewards_model = Some(take(&mut cursor)?);
                    let ftoken_mint = Some(take(&mut cursor)?);
                    let rate_model = take(&mut cursor)?;
                    if with_rate_model {
                        require_keys_eq!(
                            *rate_model.key,
                            derive_juplend_rate_model(&mint).0,
                            MarginfiError::JuplendLendingValidationFailed
                        );
                    }
                    RewardsAccounts {
                        rewards_model,
                        ftoken_mint,
                        rate_model: with_rate_model.then_some(rate_model),
                        ..Default::default()
                    }
                }
                _ => RewardsAccounts::default(),
            }
        } else {
            RewardsAccounts::default()
        };
        require_gte!(
            remaining.len(),
            cursor + oracle_n,
            MarginfiError::WrongNumberOfOracleAccounts
        );
        let oracles = &remaining[cursor..cursor + oracle_n];
        cursor += oracle_n;
        banks.push(ParsedBank {
            key: bank_ai.key(),
            loader,
            token_reserve,
            rewards,
            oracles,
        });
    }
    Ok((banks, &remaining[cursor..]))
}

/// The highest bank index a keeper move list references, plus one.
fn referenced_bank_count(moves: &[RebalanceMove]) -> usize {
    moves
        .iter()
        .map(|m| m.src_index.max(m.dst_index) as usize)
        .max()
        .map(|max_idx| max_idx + 1)
        .unwrap_or(0)
}

/// Freshen a native bank's cached supply rate in place (accrue interest + recompute cache), so the
/// improvement gate reads a current rate rather than a lagged one. No-op for integration banks, whose
/// rate comes from the venue reserve (refreshed by the keeper's crank + the staleness check).
fn accrue_native_bank(
    parsed: &ParsedBank,
    group: &AccountLoader<MarginfiGroup>,
    clock: &Clock,
) -> MarginfiResult {
    let is_integration = { is_integration_asset_tag(parsed.loader.load()?.config.asset_tag) };
    if is_integration {
        return Ok(());
    }
    let group = group.load()?;
    let mut bank = parsed.loader.load_mut()?;
    bank.accrue_interest(
        clock.unix_timestamp,
        &group,
        #[cfg(not(feature = "client"))]
        parsed.key,
    )?;
    bank.update_bank_cache(&group)?;
    Ok(())
}

pub fn start_rebalance<'info>(
    ctx: Context<'info, StartRebalance<'info>>,
    moves: Vec<RebalanceMove>,
    execution_seq: u64,
) -> MarginfiResult {
    validate_not_cpi_by_stack_height()?;
    {
        let mut account = ctx.accounts.marginfi_account.load_mut()?;
        check_eq!(
            execution_seq,
            account.rebalance_execution_seq,
            MarginfiError::RebalanceStaleExecutionSeq
        );
        account.rebalance_execution_seq = execution_seq.checked_add(1).ok_or_else(math_error!())?;
    }
    let clock = Clock::get()?;
    let group_key = ctx.accounts.group.key();
    let remaining = ctx.remaining_accounts;

    check!(
        !moves.is_empty() && moves.len() <= MAX_REBALANCE_MOVES,
        MarginfiError::IllegalBalanceState
    );
    let order = ctx.accounts.rebalance_order.load()?;
    check!(
        (clock.unix_timestamp as u64)
            >= order
                .last_exec_timestamp
                .checked_add(order.cooldown_seconds)
                .ok_or_else(math_error!())?,
        MarginfiError::RebalanceCooldown
    );
    // The parsed set is the order's whole allowlist, not only the banks the moves touch.
    let bank_count = order.allowed_bank_count as usize;
    check!(
        (2..=MAX_REBALANCE_BANKS).contains(&bank_count),
        MarginfiError::RebalanceBankNotAllowed
    );
    let allowed = &order.allowed_banks[..bank_count];
    let min_imp = I80F48::from(order.min_improvement);

    let (listed, tail) = parse_rebalance_banks(remaining, &group_key, bank_count, true, true)?;
    check!(tail.is_empty(), MarginfiError::WrongNumberOfOracleAccounts);

    // `parse_rebalance_banks` rejects duplicates and yields exactly `allowed.len()` banks, so
    // membership here makes the parsed set the allowlist exactly.
    let mut banks: Vec<ParsedBank> = Vec::with_capacity(listed.len());
    // An emergency bank is kept only when the order pays a tip. What the account holds there is
    // part of the total the tip is divided by.
    let mut emergency_banks: Vec<ParsedBank> = Vec::new();
    for parsed in listed {
        check!(
            allowed.contains(&parsed.key),
            MarginfiError::RebalanceBankNotAllowed
        );
        let in_emergency = {
            let bank = parsed.loader.load()?;
            check!(
                bank.mint == order.mint,
                MarginfiError::RebalanceMintMismatch
            );
            venue_in_emergency(&bank, parsed.oracles, parsed.rewards)?
        };
        if !in_emergency {
            banks.push(parsed);
        } else if order.keeper_tip != 0 {
            emergency_banks.push(parsed);
        }
    }
    // The moves index the banks that take part.
    check!(
        referenced_bank_count(&moves) <= banks.len(),
        MarginfiError::RebalanceBankNotAllowed
    );

    // Freshen native banks before reading their rates (integration banks were refreshed by the
    // keeper's venue crank, enforced by the staleness check inside `rate_of`).
    for parsed in banks.iter() {
        accrue_native_bank(parsed, &ctx.accounts.group, &clock)?;
    }

    // All referenced banks hold the same mint, so conservation is proven on token principal (the
    // underlying-token count), independent of any per-bank oracle price. Snapshot each bank's pre-move
    // underlying amount after it clears the allowlist + mint checks.
    let account = ctx.accounts.marginfi_account.load()?;
    let mut rates: Vec<I80F48> = Vec::with_capacity(banks.len());
    let mut capacity: Vec<I80F48> = Vec::with_capacity(banks.len());
    let mut ref_banks: Vec<RebalanceRefBank> = Vec::with_capacity(banks.len());
    // Native banks price from their own curve and totals, captured once here and reused below.
    let mut models: Vec<Option<NativeRateModel>> = Vec::with_capacity(banks.len());
    for parsed in banks.iter() {
        let bank = parsed.loader.load()?;
        check!(
            bank.config.asset_tag != ASSET_TAG_SOLEND,
            MarginfiError::RebalanceVenueUnsupported
        );
        let model = if is_integration_asset_tag(bank.config.asset_tag) {
            None
        } else {
            Some(NativeRateModel::new(&bank)?)
        };
        let rate = match &model {
            Some(model) => model.rate_at(0)?,
            None => rate_of(
                &bank,
                parsed.oracles,
                parsed.token_reserve,
                parsed.rewards,
                &clock,
            )?,
        };
        let multiplier = venue_multiplier(&bank, parsed.oracles, &clock)?;
        let pre = bank_underlying(&account, &parsed.key, &bank, multiplier)?;
        rates.push(rate);
        capacity.push(deposit_capacity_of(
            &bank,
            multiplier,
            parsed.oracles,
            deposit_is_halt_safe(&account, &parsed.key),
            &clock,
        )?);
        ref_banks.push(RebalanceRefBank {
            bank: parsed.key,
            pre_underlying: pre.into(),
            tag: account
                .lending_account
                .get_balance(&parsed.key)
                .map_or(0, |b| b.tag),
            _pad0: [0; 6],
        });
        models.push(model);
    }

    let mut emergency_ref_banks: Vec<RebalanceRefBank> = Vec::new();
    for parsed in emergency_banks.iter() {
        let balance = match account.lending_account.get_balance(&parsed.key) {
            Some(b) if !b.is_empty(BalanceSide::Assets) => b,
            _ => continue,
        };
        let bank = parsed.loader.load()?;
        let multiplier = venue_stored_multiplier(&bank, parsed.oracles)?;
        emergency_ref_banks.push(RebalanceRefBank {
            bank: parsed.key,
            pre_underlying: bank_underlying(&account, &parsed.key, &bank, multiplier)?.into(),
            tag: balance.tag,
            _pad0: [0; 6],
        });
    }

    // Tokens each bank receives across all declared moves. A bank may not be both a source and a
    // destination, so a destination's post-move supply is its current supply plus this inflow.
    let mut inflow = vec![I80F48::ZERO; banks.len()];
    for m in moves.iter() {
        check!(
            !moves.iter().any(|o| o.dst_index == m.src_index),
            MarginfiError::RebalanceBankSourceAndDestination
        );
        let d = m.dst_index as usize;
        inflow[d] = inflow[d]
            .checked_add(I80F48::from(m.amount))
            .ok_or_else(math_error!())?;
    }

    // An order-tagged balance moves whole, alone, into a bank the account holds nothing in.
    let mut tagged_dst = vec![false; banks.len()];
    for m in moves.iter() {
        let (s, d) = (m.src_index as usize, m.dst_index as usize);
        check!(
            ref_banks[d].tag == 0,
            MarginfiError::RebalanceTaggedBalanceSplit
        );
        if ref_banks[s].tag != 0 {
            tagged_dst[d] = true;
            // Every move out of `s` targets `d`, and every move into `d` comes from `s`.
            check!(
                account.lending_account.get_balance(&banks[d].key).is_none()
                    && moves
                        .iter()
                        .all(|o| (o.src_index == m.src_index) == (o.dst_index == m.dst_index)),
                MarginfiError::RebalanceTaggedBalanceSplit
            );
        }
    }

    // Every referenced bank holds the order's mint, so one decimals value scales all of them.
    let mint_decimals = banks[0].loader.load()?.mint_decimals;
    let inflow_native = inflow
        .iter()
        .map(|ui| to_native(mint_decimals, *ui))
        .collect::<MarginfiResult<Vec<u64>>>()?;

    // The supply rate bank `i` would pay after `extra_native` more tokens are deposited into it.
    let rate_after = |i: usize, extra_native: u64| -> MarginfiResult<I80F48> {
        match &models[i] {
            Some(model) => model.rate_at(extra_native),
            None => {
                let parsed = &banks[i];
                rate_at(
                    &*parsed.loader.load()?,
                    parsed.oracles,
                    parsed.token_reserve,
                    parsed.rewards,
                    extra_native,
                    &clock,
                )
            }
        }
    };

    // Each bank's supply rate with all of its declared inflow deposited. A native bank's rate only
    // falls as supply grows, so this is also its highest possible rate for any further deposit.
    let mut landed: Vec<I80F48> = Vec::with_capacity(banks.len());
    for i in 0..banks.len() {
        landed.push(if inflow_native[i] == 0 {
            rates[i]
        } else {
            rate_after(i, inflow_native[i])?
        });
    }

    // Every other bank is priced with this move's tokens added on top of its own declared inflow:
    // the rate those tokens would earn there instead of at the destination.
    for m in moves.iter() {
        let d = m.dst_index as usize;
        // The destination must beat the source, as the source stands today, by the margin.
        check!(
            landed[d]
                > rates[m.src_index as usize]
                    .checked_add(min_imp)
                    .ok_or_else(math_error!())?,
            MarginfiError::RebalanceNotImproving
        );
        // A tagged balance is priced as its whole pile, the destination's entire inflow.
        let tagged = ref_banks[m.src_index as usize].tag != 0;
        let (amount, amount_native) = if tagged {
            (inflow[d], inflow_native[d])
        } else {
            let amount = I80F48::from(m.amount);
            (amount, to_native(mint_decimals, amount)?)
        };
        // Skip full banks, native banks at or below the destination's rate with their own inflow
        // (more deposits only lower a native rate), and banks these tokens cannot legally enter.
        for i in 0..banks.len() {
            if i == d
                || inflow[i] >= capacity[i]
                || (models[i].is_some() && landed[i] <= landed[d])
                || ref_banks[i].tag != 0
                || tagged_dst[i]
            {
                continue;
            }
            if tagged
                && (inflow[i] > I80F48::ZERO
                    || amount > capacity[i]
                    || account.lending_account.get_balance(&banks[i].key).is_some())
            {
                continue;
            }
            // A bank with less room than this move is priced full: the most of these tokens it holds.
            let extra_native =
                if inflow[i].checked_add(amount).ok_or_else(math_error!())? <= capacity[i] {
                    inflow_native[i]
                        .checked_add(amount_native)
                        .ok_or_else(math_error!())?
                } else {
                    to_native(mint_decimals, capacity[i])?
                };
            // Room under one native unit takes none of these tokens.
            if extra_native == inflow_native[i] {
                continue;
            }
            let candidate = rate_after(i, extra_native)?;
            check!(candidate <= landed[d], MarginfiError::RebalanceNotBestVenue);
        }
    }

    {
        let mut record = ctx.accounts.rebalance_record.load_init()?;
        record.initialize(
            ctx.accounts.rebalance_order.key(),
            ctx.accounts.marginfi_account.key(),
            ctx.accounts.executor.key(),
            &ref_banks,
            &emergency_ref_banks,
            &rates,
            &moves,
            &account,
        )?;
    }

    drop(account);
    {
        let mut account = ctx.accounts.marginfi_account.load_mut()?;
        account.set_flag(ACCOUNT_IN_REBALANCE, false);
    }
    validate_rebalance_instructions(
        &ctx.accounts.instruction_sysvar,
        &ctx.accounts.marginfi_account.key(),
        allowed,
        &order.mint,
    )?;
    Ok(())
}

#[derive(Accounts)]
#[instruction(moves: Vec<RebalanceMove>, execution_seq: u64)]
pub struct StartRebalance<'info> {
    #[account(
        constraint = !group.load()?.is_protocol_paused() @ MarginfiError::ProtocolPaused
    )]
    pub group: AccountLoader<'info, MarginfiGroup>,
    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = !marginfi_account.load()?.get_flag(
            ORDER_BLOCKING_FLAGS | ACCOUNT_IN_ORDER_EXECUTION | ACCOUNT_IN_REBALANCE
        ) @ MarginfiError::UnexpectedOrderExecutionState,
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,
    #[account(has_one = marginfi_account @ MarginfiError::Unauthorized)]
    pub rebalance_order: AccountLoader<'info, RebalanceOrder>,
    /// CHECK: The registered executor signs the matching end instruction.
    #[account(constraint = group.load()?.is_keeper(executor.key) @ MarginfiError::KeeperNotWhitelisted)]
    pub executor: UncheckedAccount<'info>,
    #[account(
        init,
        payer = fee_payer,
        space = 8 + RebalanceRecord::LEN,
        seeds = [
            REBALANCE_RECORD_SEED.as_bytes(),
            marginfi_account.key().as_ref(),
            &execution_seq.to_le_bytes(),
        ],
        bump,
    )]
    pub rebalance_record: AccountLoader<'info, RebalanceRecord>,
    #[account(mut)]
    pub fee_payer: Signer<'info>,
    /// CHECK: validated by address.
    #[account(address = solana_instructions_sysvar::id())]
    pub instruction_sysvar: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
    // The order's allowed banks follow in remaining_accounts, one block each (deduped). The moves
    // index those that take part: [bank, (JupLend reserve), oracles]...
}

impl<'info> Hashable for StartRebalance<'info> {
    fn get_hash() -> [u8; 8] {
        get_discrim_hash("global", "marginfi_account_start_rebalance")
    }
}

pub fn end_rebalance<'info>(ctx: Context<'info, EndRebalance<'info>>) -> MarginfiResult {
    validate_not_cpi_by_stack_height()?;
    let clock = Clock::get()?;
    let group_key = ctx.accounts.group.key();
    let remaining = ctx.remaining_accounts;

    let (ref_keys, order_amount, keeper_tip, settle_delay, min_imp) = {
        let record = ctx.accounts.rebalance_record.load()?;
        let order = ctx.accounts.rebalance_order.load()?;
        // A record is finalized (move_timestamp set) exactly once. Exactly one start runs per
        // transaction and any record from a prior transaction is already finalized or closed, so this
        // forces `end` to finalize only the fresh record its paired `start` just created, binding the
        // sandwich and blocking a start(order_A) + end(order_B) tip re-escrow.
        check!(
            record.move_timestamp == 0,
            MarginfiError::RebalanceMalformedSandwich
        );
        let n = record.ref_bank_count as usize;
        (
            record.ref_banks[..n]
                .iter()
                .map(|r| r.bank)
                .collect::<Vec<_>>(),
            order.amount,
            order.keeper_tip,
            order.cooldown_seconds.clamp(
                REBALANCE_SETTLE_DELAY_MIN_SECONDS,
                REBALANCE_SETTLE_DELAY_MAX_SECONDS,
            ),
            I80F48::from(order.min_improvement),
        )
    };

    // Remaining layout: [referenced bank blocks][post-move health observation set]. Parse exactly the
    // recorded banks (order and identity must match the record's indices); the tail is the health set.
    let (banks, health_obs) =
        parse_rebalance_banks(remaining, &group_key, ref_keys.len(), true, false)?;
    for (parsed, key) in banks.iter().zip(ref_keys.iter()) {
        require_keys_eq!(parsed.key, *key, MarginfiError::InvalidBankAccount);
    }

    let mut health_cache = HealthCache::zeroed();
    let (value_moved, tip_pending, move_yield_indices) = {
        let mut account = ctx.accounts.marginfi_account.load_mut()?;

        // Every referenced bank holds the order's mint, so one decimals value scales all of them.
        let mint_decimals = banks[0].loader.load()?.mint_decimals;

        // Measure every referenced bank once: its post-move underlying-token amount (for
        // reconciliation) and its yield index (recorded so settlement can measure realized yield).
        let mut post_underlying: Vec<I80F48> = Vec::with_capacity(banks.len());
        let mut yield_indices: Vec<I80F48> = Vec::with_capacity(banks.len());
        // Venues settle in whole accounting tokens, so the widest multiplier is the largest
        // rounding unit any leg can produce. Seeded at 1 so a native-only set keeps the raw bound.
        let mut max_multiplier = I80F48::ONE;
        for parsed in banks.iter() {
            let bank = parsed.loader.load()?;
            let multiplier = venue_multiplier(&bank, parsed.oracles, &clock)?;
            max_multiplier = max_multiplier.max(multiplier);
            post_underlying.push(bank_underlying(&account, &parsed.key, &bank, multiplier)?);
            yield_indices.push(yield_index_of(&bank, multiplier)?);
        }

        // Every move must not have inverted its rate advantage (the destination still beats the source
        // after the move's own market impact).
        let record = ctx.accounts.rebalance_record.load()?;
        let mut post_rates = [None; MAX_REBALANCE_BANKS];
        for m in record.active_moves() {
            let d = m.dst_index as usize;
            // The destination is measured AFTER its own deposit diluted it; the source is the rate it
            // stood at before the move.
            let post_rate = match post_rates[d] {
                Some(rate) => rate,
                None => {
                    let parsed = &banks[d];
                    let rate = rate_of(
                        &*parsed.loader.load()?,
                        parsed.oracles,
                        parsed.token_reserve,
                        parsed.rewards,
                        &clock,
                    )?;
                    post_rates[d] = Some(rate);
                    rate
                }
            };
            let pre_src = I80F48::from(record.pre_rate[m.src_index as usize]);
            check!(
                post_rate > pre_src.checked_add(min_imp).ok_or_else(math_error!())?,
                MarginfiError::RebalanceOvershoot
            );
        }

        // Reconcile the declared moves against the real per-bank underlying-token deltas. This proves
        // token-principal conservation (each bank's delta matches its declared net flow within dust) and,
        // with the per-move improvement check, that every token moved to a strictly better venue.
        let (total_moved, total_ref_pre, dust) =
            record.reconcile(&post_underlying, mint_decimals, max_multiplier)?;
        check!(
            total_moved > I80F48::ZERO,
            MarginfiError::RebalanceIncompleteMove
        );

        // Per-withdraw health checks are skipped while ACCOUNT_IN_REBALANCE is set, so recompute
        // health once here over the post-move balance set. The bar is MAINTENANCE, so a move may
        // reduce initial-weighted collateral as long as the account stays non-liquidatable.
        let group = ctx.accounts.group.load()?;
        check_rebalance_health_and_refresh_premium(
            &mut account,
            &group,
            health_obs,
            &mut health_cache,
            clock.unix_timestamp as u64,
        )?;

        // Re-arm the circuit-breaker price gate the per-leg withdraws skipped while deferring: a
        // risk-carrying rebalance reverts if any post-move bank's live price has jumped past the
        // breach threshold. A liability-free rebalance is price-independent (conservation is token
        // principal), so it skips the gate, matching the withdraw leg.
        if account.lending_account.has_liabilities() {
            run_cb_price_gate_skip_zero_weight(&account, &group, health_obs)?;
        }

        record.verify_others_unchanged(&account)?;
        record.carry_tags(&mut account)?;

        // `order.amount` (native) is a per-execution token budget: the move may relocate at most this
        // many underlying tokens across all banks. Unlimited (0) means no cap. All banks share the mint,
        // so the budget is simply the raw amount in whole-token (UI) units.
        let amount_budget = if order_amount == 0 {
            None
        } else {
            Some(calc_value(
                I80F48::from_num(order_amount),
                I80F48::ONE,
                mint_decimals,
                None,
            )?)
        };
        if let Some(cap) = amount_budget {
            check!(
                total_moved <= cap.checked_add(dust).ok_or_else(math_error!())?,
                MarginfiError::RebalanceExceedsAmount
            );
        }

        // Proportional tip over a stable denominator: `keeper_tip * (moved / target)`, all in tokens.
        // `target` is the order's `amount` budget (stable across executions) or the full referenced
        // position when unlimited. Denominating over every referenced bank's start amount (not just the
        // banks the keeper drained) keeps the tip invariant to how the move is split, so fragmenting or
        // draining a single small source earns no more. The tip is drawn only from lamports above the
        // pool's rent-exempt reserve, so the reserve is never paid out and the pool is never left in a
        // rent-paying state.
        let spendable = ctx
            .accounts
            .fee_pool
            .lamports()
            .saturating_sub(Rent::get()?.minimum_balance(0));
        let target_value = amount_budget
            .map(|cap| cap.min(total_ref_pre))
            .unwrap_or(total_ref_pre);
        let tip_paid = if keeper_tip == 0 || target_value <= I80F48::ZERO {
            0
        } else {
            let fraction = total_moved
                .checked_div(target_value)
                .ok_or_else(math_error!())?
                .min(I80F48::from_num(1));
            let owed = I80F48::from_num(keeper_tip)
                .checked_mul(fraction)
                .ok_or_else(math_error!())?;
            owed.floor().to_num::<u64>().min(spendable)
        };
        (total_moved, tip_paid, yield_indices)
    };

    // Record the move-time yield indices, the timestamp, and the tip. The tip is NOT paid here: it is
    // escrowed into the record and released later by `settle_rebalance_tip` only if the destinations
    // realized more yield than the sources over the settlement window. This defeats cross-transaction
    // (Jito bundle) rate manipulation, where a transient rate spike qualifies the move and is reverted
    // in the same bundle: the spike leaves no realized yield, so the tip is never paid.
    {
        let mut record = ctx.accounts.rebalance_record.load_mut()?;
        for (i, idx) in move_yield_indices.iter().enumerate() {
            record.move_yield_index[i] = (*idx).into();
        }
        record.move_timestamp = clock.unix_timestamp as u64;
        record.pending_tip = tip_pending;
        record.settle_delay = settle_delay;
    }
    {
        let mut account = ctx.accounts.marginfi_account.load_mut()?;
        commit_health_cache(&mut account, health_cache, clock.unix_timestamp)?;
        account.liquidation_tagged_at = 0;
        account.unset_flag(ACCOUNT_IN_REBALANCE, false);
        account.lending_account.sort_balances();
        account.sync_indexer_flags();
        account.last_update = clock.unix_timestamp as u64;
    }
    {
        let mut order = ctx.accounts.rebalance_order.load_mut()?;
        order.last_exec_timestamp = clock.unix_timestamp as u64;
    }

    // Escrow the tip out of the fee pool into the record so a later pool withdrawal can't strip the
    // keeper's earned tip before settlement.
    pay_from_fee_pool(
        &ctx.accounts.fee_pool,
        &ctx.accounts.rebalance_record.to_account_info(),
        &ctx.accounts.system_program,
        &ctx.accounts.marginfi_account.key(),
        ctx.bumps.fee_pool,
        tip_pending,
    )?;

    if tip_pending == 0 {
        ctx.accounts
            .rebalance_record
            .close(ctx.accounts.executor.to_account_info())?;
    }

    let (authority, group) = {
        let account = ctx.accounts.marginfi_account.load()?;
        (account.authority, account.group)
    };
    emit!(RebalanceExecutedEvent {
        header: AccountEventHeader {
            signer: Some(ctx.accounts.executor.key()),
            marginfi_account: ctx.accounts.marginfi_account.key(),
            marginfi_account_authority: authority,
            marginfi_group: group,
        },
        rebalance_order: ctx.accounts.rebalance_order.key(),
        executor: ctx.accounts.executor.key(),
        bank_count: ref_keys.len() as u8,
        value_moved: value_moved.into(),
        tip_escrowed: tip_pending,
    });
    Ok(())
}

/// Rebalance completion needs one health pass for the whole sandwich and, like every completed
/// balance-changing instruction, refreshes the variable-borrow premium snapshots. Keeping the
/// scratch in this non-inlined helper preserves the end instruction's SBF stack budget.
#[inline(never)]
fn check_rebalance_health_and_refresh_premium<'info>(
    account: &mut MarginfiAccount,
    group: &MarginfiGroup,
    health_obs: &'info [AccountInfo<'info>],
    health_cache: &mut HealthCache,
    now: u64,
) -> MarginfiResult {
    let mut premium_scratch = PremiumScratch::default();
    check_account_maint_health(
        account,
        group,
        health_obs,
        &mut Some(health_cache),
        &mut Some(&mut premium_scratch),
    )?;
    account.update_premium_snapshots(group, &premium_scratch, now, false)
}

#[derive(Accounts)]
pub struct EndRebalance<'info> {
    #[account(
        constraint = !group.load()?.is_protocol_paused() @ MarginfiError::ProtocolPaused
    )]
    pub group: AccountLoader<'info, MarginfiGroup>,
    #[account(
        mut,
        has_one = group @ MarginfiError::InvalidGroup,
        constraint = {
            let acc = marginfi_account.load()?;
            acc.get_flag(ACCOUNT_IN_REBALANCE) && !acc.get_flag(ORDER_BLOCKING_FLAGS)
        } @ MarginfiError::UnexpectedOrderExecutionState,
    )]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,
    #[account(mut, has_one = marginfi_account @ MarginfiError::Unauthorized)]
    pub rebalance_order: AccountLoader<'info, RebalanceOrder>,
    // Closed here only when nothing is escrowed; otherwise it holds the tip and the move-time yield
    // indices until `settle_rebalance_tip`.
    #[account(
        mut,
        has_one = executor @ MarginfiError::Unauthorized,
        constraint = rebalance_record.load()?.order == rebalance_order.key()
            @ MarginfiError::Unauthorized,
    )]
    pub rebalance_record: AccountLoader<'info, RebalanceRecord>,
    #[account(mut)]
    pub executor: Signer<'info>,
    #[account(
        mut,
        seeds = [REBALANCE_FEE_POOL_SEED.as_bytes(), marginfi_account.key().as_ref()],
        bump,
    )]
    pub fee_pool: SystemAccount<'info>,
    pub system_program: Program<'info, System>,
    // Referenced banks then the health set follow in remaining_accounts:
    // [bank, (JupLend reserve), oracles]...[bank, oracle per active balance].
}

impl<'info> Hashable for EndRebalance<'info> {
    fn get_hash() -> [u8; 8] {
        get_discrim_hash("global", "marginfi_account_end_rebalance")
    }
}

/// (permissionless) Settle a rebalance's escrowed keeper tip after the settlement delay. Measures the
/// realized supply yield each referenced bank earned since the move (current yield index vs the
/// recorded move-time index) and pays the escrowed tip to the recorded executor only if every move's
/// destination out-yielded its source; otherwise the tip is refunded to the fee pool, or forfeited to
/// the executor when the pool was drained below its rent-exempt reserve. Either way the record is
/// closed and its rent returns to the recorded executor, who fronted it at `start_rebalance`. Anyone
/// may call it; both the tip and the rent always go to the recorded keeper, not the caller. It also
/// runs after the marginfi account is closed, so a record can never be stranded.
pub fn settle_rebalance_tip<'info>(
    ctx: Context<'info, SettleRebalanceTip<'info>>,
) -> MarginfiResult {
    validate_not_cpi_by_stack_height()?;
    let clock = Clock::get()?;
    let group_key = ctx.accounts.group.key();
    let remaining = ctx.remaining_accounts;

    let (ref_keys, move_ts, pending_tip, move_indices, settle_delay, order_key) = {
        let record = ctx.accounts.rebalance_record.load()?;
        let n = record.ref_bank_count as usize;
        (
            record.ref_banks[..n]
                .iter()
                .map(|r| r.bank)
                .collect::<Vec<_>>(),
            record.move_timestamp,
            record.pending_tip,
            record.move_yield_index[..n]
                .iter()
                .map(|w| I80F48::from(*w))
                .collect::<Vec<_>>(),
            record.settle_delay,
            record.order,
        )
    };

    check!(
        (clock.unix_timestamp as u64)
            >= move_ts
                .checked_add(settle_delay)
                .ok_or_else(math_error!())?,
        MarginfiError::RebalanceSettleTooEarly
    );

    let (banks, _tail) =
        parse_rebalance_banks(remaining, &group_key, ref_keys.len(), false, false)?;
    for (parsed, key) in banks.iter().zip(ref_keys.iter()) {
        require_keys_eq!(parsed.key, *key, MarginfiError::InvalidBankAccount);
    }

    // Bring native banks' `asset_share_value` current so the realized-yield read reflects interest
    // accrued over the whole window (integration multipliers are refreshed by the caller's venue crank
    // and staleness-checked in `venue_multiplier`).
    let mut current_indices: Vec<I80F48> = Vec::with_capacity(banks.len());
    for parsed in banks.iter() {
        accrue_native_bank(parsed, &ctx.accounts.group, &clock)?;
        let bank = parsed.loader.load()?;
        let multiplier = venue_multiplier(&bank, parsed.oracles, &clock)?;
        current_indices.push(yield_index_of(&bank, multiplier)?);
    }

    // A move realized its intended improvement iff the destination's index grew strictly more than
    // the source's over the window: `cur[dst]/move[dst] > cur[src]/move[src]`. Cross-multiplied to
    // avoid division (all indices are positive). A transient rate spike leaves no index growth, and a
    // move to a merely-equal venue realizes no benefit, so both fail here and pay nothing.
    let realized = {
        let record = ctx.accounts.rebalance_record.load()?;
        let mut ok = true;
        for m in record.active_moves() {
            let (s, d) = (m.src_index as usize, m.dst_index as usize);
            let lhs = current_indices[d]
                .checked_mul(move_indices[s])
                .ok_or_else(math_error!())?;
            let rhs = current_indices[s]
                .checked_mul(move_indices[d])
                .ok_or_else(math_error!())?;
            if lhs <= rhs {
                ok = false;
                break;
            }
        }
        ok
    };

    // Release the escrowed tip: to the keeper if the move realized yield, else back to the fee pool.
    // The record is program-owned, so move lamports directly; Anchor's `close` returns the base rent
    // to the recorded executor afterward.
    let record_ai = ctx.accounts.rebalance_record.to_account_info();
    // The pool is credited only while it is already rent-exempt. An authority who drained it between
    // the move and settlement forfeits the refund to the executor, since crediting a drained pool
    // would leave it rent-paying and the runtime rejects that outright.
    let refunded = !realized && ctx.accounts.fee_pool.lamports() >= Rent::get()?.minimum_balance(0);
    let dest_ai = if refunded {
        ctx.accounts.fee_pool.to_account_info()
    } else {
        ctx.accounts.executor.to_account_info()
    };
    if pending_tip > 0 {
        **record_ai.try_borrow_mut_lamports()? = record_ai
            .lamports()
            .checked_sub(pending_tip)
            .ok_or_else(math_error!())?;
        **dest_ai.try_borrow_mut_lamports()? = dest_ai
            .lamports()
            .checked_add(pending_tip)
            .ok_or_else(math_error!())?;
    }

    let marginfi_account_info = ctx.accounts.marginfi_account.to_account_info();
    // Loading the account is only for event metadata. A closed legacy-keypair account may have been
    // recreated with unrelated data, so a load failure must not prevent settlement.
    let (authority, group) = match load_marginfi_account_unless_closed(&marginfi_account_info)
        .ok()
        .flatten()
    {
        Some(account) => (account.authority, account.group),
        None => (Pubkey::default(), Pubkey::default()),
    };
    emit!(RebalanceTipSettledEvent {
        header: AccountEventHeader {
            signer: Some(ctx.accounts.caller.key()),
            marginfi_account: ctx.accounts.marginfi_account.key(),
            marginfi_account_authority: authority,
            marginfi_group: group,
        },
        rebalance_order: order_key,
        executor: ctx.accounts.executor.key(),
        realized,
        tip_paid: if refunded { 0 } else { pending_tip },
    });
    Ok(())
}

#[derive(Accounts)]
pub struct SettleRebalanceTip<'info> {
    pub group: AccountLoader<'info, MarginfiGroup>,
    /// CHECK: unchecked so settlement still works after the marginfi account is closed. The
    /// record's `has_one` pins this key; `group` is pinned by the recorded banks, which must belong
    /// to it.
    pub marginfi_account: UncheckedAccount<'info>,
    #[account(
        mut,
        close = executor,
        has_one = marginfi_account @ MarginfiError::Unauthorized,
    )]
    pub rebalance_record: AccountLoader<'info, RebalanceRecord>,
    /// CHECK: the recorded keeper; receives the tip and the record's rent. Validated to equal
    /// `record.executor`.
    #[account(
        mut,
        constraint = executor.key() == rebalance_record.load()?.executor
            @ MarginfiError::Unauthorized,
    )]
    pub executor: UncheckedAccount<'info>,
    #[account(
        mut,
        seeds = [REBALANCE_FEE_POOL_SEED.as_bytes(), marginfi_account.key().as_ref()],
        bump,
    )]
    pub fee_pool: SystemAccount<'info>,
    /// The permissionless caller; pays the tx.
    #[account(mut)]
    pub caller: Signer<'info>,
    // Referenced banks follow in remaining_accounts (same layout as start/end):
    // [bank, (JupLend reserve), oracles]...
}

impl<'info> Hashable for SettleRebalanceTip<'info> {
    fn get_hash() -> [u8; 8] {
        get_discrim_hash("global", "marginfi_account_settle_rebalance_tip")
    }
}
