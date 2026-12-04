use crate::{
    check, check_eq,
    constants::{
        DEFAULT_POSITION_TRANSFER_FEE_LAMPORTS, DEFAULT_POSITION_TRANSFER_MIN_VALUE_USD_CENTS,
    },
    events::RateLimitFlowEvent,
    state::{
        bank::BankImpl,
        marginfi_account::{calc_value, get_remaining_accounts_per_bank},
        price::{OraclePriceFeedAdapter, OraclePriceWithMultiplier, PriceAdapter},
        rate_limiter::{
            should_skip_rate_limit, BankRateLimiterImpl, GroupRateLimiterImpl, RateLimitWindowImpl,
        },
    },
    MarginfiError, MarginfiResult,
};
use anchor_lang::prelude::*;
use anchor_spl::{
    token::Token,
    token_2022::spl_token_2022::{
        self,
        extension::{
            transfer_fee::{TransferFee, TransferFeeConfig},
            transfer_hook::TransferHook,
            BaseStateWithExtensions, StateWithExtensions,
        },
    },
    token_interface::Mint,
};
use fixed::types::I80F48;
use marginfi_type_crate::{
    constants::{ASSET_TAG_DRIFT, ASSET_TAG_JUPLEND, ASSET_TAG_KAMINO, ASSET_TAG_SOLEND},
    types::{
        Bank, BankOperationalState, FeeState, MarginfiAccount, MarginfiGroup, OraclePriceType,
        OraclePriceWithConfidence, PriceBias, WrappedI80F48,
    },
};

pub trait NumTraitsWithTolerance<T> {
    fn is_zero_with_tolerance(&self, t: T) -> bool;
    fn is_positive_with_tolerance(&self, t: T) -> bool;
}

impl<T> NumTraitsWithTolerance<T> for I80F48
where
    I80F48: PartialOrd<T>,
{
    fn is_zero_with_tolerance(&self, t: T) -> bool {
        self.abs() < t
    }

    fn is_positive_with_tolerance(&self, t: T) -> bool {
        self.gt(&t)
    }
}

pub fn calculate_pre_fee_spl_deposit_amount(
    mint_ai: AccountInfo,
    post_fee_amount: u64,
    epoch: u64,
) -> MarginfiResult<u64> {
    if mint_ai.owner.eq(&Token::id()) {
        return Ok(post_fee_amount);
    }

    let mint_data = mint_ai.try_borrow_data()?;
    let mint = StateWithExtensions::<spl_token_2022::state::Mint>::unpack(&mint_data)?;

    match mint.get_extension::<TransferFeeConfig>() {
        Ok(transfer_fee_config) => {
            let epoch_fee = transfer_fee_config.get_epoch_fee(epoch);
            let pre_fee_amount = calculate_pre_fee_amount(epoch_fee, post_fee_amount).unwrap();
            Ok(pre_fee_amount)
        }
        Err(_) => Ok(post_fee_amount),
    }
}

pub fn calculate_post_fee_spl_deposit_amount(
    mint_ai: AccountInfo,
    input_amount: u64,
    epoch: u64,
) -> MarginfiResult<u64> {
    if mint_ai.owner.eq(&Token::id()) {
        return Ok(input_amount);
    }

    let mint_data = mint_ai.try_borrow_data()?;
    let mint = StateWithExtensions::<spl_token_2022::state::Mint>::unpack(&mint_data)?;

    let fee = if let Ok(transfer_fee_config) = mint.get_extension::<TransferFeeConfig>() {
        transfer_fee_config
            .calculate_epoch_fee(epoch, input_amount)
            .unwrap()
    } else {
        0
    };

    let output_amount = input_amount
        .checked_sub(fee)
        .ok_or(MarginfiError::MathError)?;

    Ok(output_amount)
}

pub fn nonzero_fee(mint_ai: AccountInfo, epoch: u64) -> MarginfiResult<bool> {
    if mint_ai.owner.eq(&Token::id()) {
        return Ok(false);
    }

    let mint_data = mint_ai.try_borrow_data()?;
    let mint = StateWithExtensions::<spl_token_2022::state::Mint>::unpack(&mint_data)?;

    if let Ok(transfer_fee_config) = mint.get_extension::<TransferFeeConfig>() {
        return Ok(u16::from(
            transfer_fee_config
                .get_epoch_fee(epoch)
                .transfer_fee_basis_points,
        ) != 0);
    }

    Ok(false)
}

/// Returns `true` if the given mint has an active transfer hook program.
/// If the hook is present but no program is active it would return false.
pub fn has_transfer_hook(mint_ai: AccountInfo) -> MarginfiResult<bool> {
    if mint_ai.owner.eq(&Token::id()) {
        return Ok(false);
    }

    let mint_data = mint_ai.try_borrow_data()?;
    let mint = StateWithExtensions::<spl_token_2022::state::Mint>::unpack(&mint_data)?;

    if let Ok(hook) = mint.get_extension::<TransferHook>() {
        let program_id: Option<Pubkey> = Option::from(hook.program_id);
        return Ok(program_id.is_some());
    }

    Ok(false)
}

/// Checks if first account is a mint account. If so, updates remaining_account -> &remaining_account[1..]
///
/// Ok(None) if Tokenkeg
pub fn maybe_take_bank_mint<'info>(
    remaining_accounts: &mut &'info [AccountInfo<'info>],
    bank: &Bank,
    token_program: &Pubkey,
) -> MarginfiResult<Option<InterfaceAccount<'info, Mint>>> {
    match *token_program {
        anchor_spl::token::ID => Ok(None),
        anchor_spl::token_2022::ID => {
            let (maybe_mint, remaining) = remaining_accounts
                .split_first()
                .ok_or(MarginfiError::T22MintRequired)?;
            *remaining_accounts = remaining;

            if bank.mint != *maybe_mint.key {
                return err!(MarginfiError::T22MintRequired);
            }

            InterfaceAccount::try_from(maybe_mint)
                .map(Option::Some)
                .map_err(|e| {
                    msg!("failed to parse mint account: {:?}", e);
                    MarginfiError::T22MintRequired.into()
                })
        }

        _ => panic!("unsupported token program"),
    }
}

const ONE_IN_BASIS_POINTS: u128 = 10_000;
/// backported fix from
/// https://github.com/solana-labs/solana-program-library/commit/20e6792179fc7f1251579c1c33a4a0feec48e15e
pub fn calculate_pre_fee_amount(transfer_fee: &TransferFee, post_fee_amount: u64) -> Option<u64> {
    let maximum_fee = u64::from(transfer_fee.maximum_fee);
    let transfer_fee_basis_points = u16::from(transfer_fee.transfer_fee_basis_points) as u128;
    match (transfer_fee_basis_points, post_fee_amount) {
        // no fee, same amount
        (0, _) => Some(post_fee_amount),
        // 0 zero out, 0 in
        (_, 0) => Some(0),
        // 100%, cap at max fee
        (ONE_IN_BASIS_POINTS, _) => maximum_fee.checked_add(post_fee_amount),
        _ => {
            let numerator = (post_fee_amount as u128).checked_mul(ONE_IN_BASIS_POINTS)?;
            let denominator = ONE_IN_BASIS_POINTS.checked_sub(transfer_fee_basis_points)?;
            let raw_pre_fee_amount = ceil_div(numerator, denominator)?;

            if raw_pre_fee_amount.checked_sub(post_fee_amount as u128)? >= maximum_fee as u128 {
                post_fee_amount.checked_add(maximum_fee)
            } else {
                // should return `None` if `pre_fee_amount` overflows
                u64::try_from(raw_pre_fee_amount).ok()
            }
        }
    }
}

// Private function from spl-program-library
fn ceil_div(numerator: u128, denominator: u128) -> Option<u128> {
    numerator
        .checked_add(denominator)?
        .checked_sub(1)?
        .checked_div(denominator)
}

/// A minimal tool to convert a hex string like "22f123639" into the byte equivalent.
#[cfg(test)]
pub fn hex_to_bytes(hex: &str) -> Vec<u8> {
    if hex.len() % 2 != 0 {
        panic!("hex string odd size");
    }
    hex.as_bytes()
        .chunks(2)
        .map(|chunk| {
            let high = chunk[0] as char;
            let low = chunk[1] as char;
            let high = high.to_digit(16).expect("Invalid hex character") as u8;
            let low = low.to_digit(16).expect("Invalid hex character") as u8;
            (high << 4) | low
        })
        .collect()
}

pub fn validate_asset_tags(bank: &Bank, marginfi_account: &MarginfiAccount) -> MarginfiResult {
    if !marginfi_type_crate::types::validate_asset_tags(bank, marginfi_account) {
        return err!(MarginfiError::AssetTagMismatch);
    };
    Ok(())
}

pub fn validate_bank_asset_tags(bank_a: &Bank, bank_b: &Bank) -> MarginfiResult {
    if !marginfi_type_crate::types::validate_bank_asset_tags(bank_a, bank_b) {
        return err!(MarginfiError::AssetTagMismatch);
    };
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub enum InstructionKind {
    /// Only fails if the bank is in `BankKilledByBankruptcy`, technically doesn't exist (yet)
    Unrestricted,
    /// E.g. withdraw, repay
    FailsInReduceState,
    /// E.g. liquidation
    FailsInPausedState,
    /// E.g. borrow, deposit
    FailsIfPausedOrReduceState,
    /// E.g. returning a position escrow
    FailsInPausedButNotKilledState,
}

// TODO remove redundant checks for these elsewhere in the program (they are nested many laters deep
// in various value delta functions)
/// Validate the bank's state does not forbid the execution of an instruction.
///
/// `is_halt_safe` marks an ix as allowed while the bank is under a circuit-breaker halt or in
/// the non-expiring `CircuitBroken` end state (for example repay/deposit, a risk-free withdraw,
/// or a caller that has already enforced risk-admin-only liquidation). Even when halt-safe, the
/// action still obeys the bank's effective operational state — and for a `CircuitBroken` bank
/// that is the *pre-break* state, so e.g. a bank that was `ReduceOnly` keeps deposits disabled.
pub fn validate_bank_state(
    bank: &Bank,
    kind: InstructionKind,
    is_halt_safe: bool,
) -> MarginfiResult {
    let fails_if_killed = !matches!(kind, InstructionKind::FailsInPausedButNotKilledState);
    if bank.config.operational_state == BankOperationalState::KilledByBankruptcy && fails_if_killed
    {
        return err!(MarginfiError::BankKilledByBankruptcy);
    }
    // Bank exists but has not completed one-time setup (e.g. JupLend seed deposit). Block every
    // operation until init runs.
    if bank.config.operational_state == BankOperationalState::Uninitialized {
        return err!(MarginfiError::BankUninitialized);
    }

    // A temporal CB halt and the non-expiring `CircuitBroken` end state both block any action
    // that isn't halt-safe (borrows, risk-carrying withdraws).
    let circuit_broken = bank.config.operational_state == BankOperationalState::CircuitBroken;
    if !is_halt_safe && (circuit_broken || bank.is_cb_halted(Clock::get()?.unix_timestamp)) {
        return err!(MarginfiError::BankCircuitBreakerHalted);
    }

    // For a `CircuitBroken` bank this resolves to the pre-break state; otherwise it is just
    // `operational_state`.
    let effective_state = bank.cb_effective_operational_state();
    if effective_state == BankOperationalState::KilledByBankruptcy && fails_if_killed {
        return err!(MarginfiError::BankKilledByBankruptcy);
    }
    if effective_state == BankOperationalState::Uninitialized {
        return err!(MarginfiError::BankUninitialized);
    }

    match kind {
        InstructionKind::FailsInReduceState if effective_state.is_reduce_only() => {
            return err!(MarginfiError::BankReduceOnly);
        }

        InstructionKind::FailsInPausedState | InstructionKind::FailsInPausedButNotKilledState
            if effective_state == BankOperationalState::Paused =>
        {
            return err!(MarginfiError::BankPaused);
        }

        InstructionKind::FailsIfPausedOrReduceState
            if matches!(
                effective_state,
                BankOperationalState::Paused
                    | BankOperationalState::ReduceOnly
                    | BankOperationalState::ReduceOnlyWithBorrowingPower
            ) =>
        {
            return match effective_state {
                BankOperationalState::Paused => {
                    err!(MarginfiError::BankPaused)
                }
                state if state.is_reduce_only() => {
                    err!(MarginfiError::BankReduceOnly)
                }
                _ => unreachable!(),
            };
        }
        _ => {}
    }

    Ok(())
}

pub fn wrapped_i80f48_to_f64(n: WrappedI80F48) -> f64 {
    let as_i80: I80F48 = n.into();
    let as_f64: f64 = as_i80.to_num();
    as_f64
}

pub fn i80f48_to_f64(n: I80F48) -> f64 {
    n.to_num()
}

/// Fetch a low-biased price for a given bank from a properly structured remaining accounts slice as
/// passed to any risk check.
///
/// * `ignore_pt_emergency` prices a PT bank through an Exponent emergency. Risk-admin paths only.
/// * Errors if bank not found or bank/oracles don't appear in the slice in the correct order
pub fn fetch_asset_price_for_bank_low_bias<'info>(
    bank_key: &Pubkey,
    bank: &Bank,
    clock: &Clock,
    remaining_accounts: &'info [AccountInfo<'info>],
    ignore_pt_emergency: bool,
) -> Result<I80F48> {
    let oracle_ais = oracle_accounts_for_bank(bank_key, bank, remaining_accounts)?;
    let pf = OraclePriceFeedAdapter::try_from_bank(bank, oracle_ais, clock, ignore_pt_emergency)?;
    let price = pf.get_price_of_type(
        OraclePriceType::RealTime,
        Some(PriceBias::Low),
        bank.config.oracle_max_confidence,
    )?;

    Ok(price)
}

/// Fetch an unbiased oracle price (no safety bias) for a given bank.
///
/// * Errors if bank not found or bank/oracles don't appear in the slice in the correct order
pub fn fetch_unbiased_price_for_bank_with_cache<'info>(
    bank_key: &Pubkey,
    bank: &Bank,
    clock: &Clock,
    remaining_accounts: &'info [AccountInfo<'info>],
) -> Result<(OraclePriceWithConfidence, OraclePriceWithMultiplier)> {
    let oracle_ais = oracle_accounts_for_bank(bank_key, bank, remaining_accounts)?;
    let prices = OraclePriceFeedAdapter::get_price_and_confidence_and_cache_of_type(
        bank,
        oracle_ais,
        clock,
        OraclePriceType::RealTime,
        false,
    )?;

    Ok(prices)
}

/// Fetch an unbiased oracle price (no safety bias) for a given bank.
///
/// * Errors if bank not found or bank/oracles don't appear in the slice in the correct order
pub fn fetch_unbiased_price_for_bank<'info>(
    bank_key: &Pubkey,
    bank: &Bank,
    clock: &Clock,
    remaining_accounts: &'info [AccountInfo<'info>],
) -> Result<OraclePriceWithConfidence> {
    let (price, _) =
        fetch_unbiased_price_for_bank_with_cache(bank_key, bank, clock, remaining_accounts)?;
    Ok(price)
}

/// Fetch an unbiased raw oracle price (no safety bias) plus integration multiplier for cache.
///
/// * Errors if bank not found or bank/oracles don't appear in the slice in the correct order
pub fn fetch_unbiased_price_for_bank_cache<'info>(
    bank_key: &Pubkey,
    bank: &Bank,
    clock: &Clock,
    remaining_accounts: &'info [AccountInfo<'info>],
) -> Result<OraclePriceWithMultiplier> {
    let (_, cache_price) =
        fetch_unbiased_price_for_bank_with_cache(bank_key, bank, clock, remaining_accounts)?;
    Ok(cache_price)
}

/// Locate a bank's oracle information from a properly formatted slice of remaining accounts.
fn oracle_accounts_for_bank<'info>(
    bank_key: &Pubkey,
    bank: &Bank,
    remaining_accounts: &'info [AccountInfo<'info>],
) -> Result<&'info [AccountInfo<'info>]> {
    let accs_needed = get_remaining_accounts_per_bank(bank)? - 1;

    let bank_idx = remaining_accounts
        .iter()
        .position(|ai| ai.key == bank_key)
        .ok_or_else(|| error!(MarginfiError::BankAccountNotFound))?;

    let start = bank_idx + 1;
    let end = start + accs_needed;

    require!(
        end <= remaining_accounts.len(),
        MarginfiError::WrongNumberOfOracleAccounts
    );

    Ok(&remaining_accounts[start..end])
}

#[macro_export]
macro_rules! assert_eq_with_tolerance {
    ($test_val:expr, $val:expr, $tolerance:expr) => {
        assert!(
            ($test_val - $val).abs() <= $tolerance,
            "assertion failed: `({} - {}) <= {}`",
            $test_val,
            $val,
            $tolerance
        );
    };
}

/// Helper function for constraint validation - checks if asset tag is valid for Kamino operations
pub fn is_kamino_asset_tag(asset_tag: u8) -> bool {
    asset_tag == ASSET_TAG_KAMINO
}

/// Helper function for constraint validation - checks if asset tag is valid for Drift operations
pub fn is_drift_asset_tag(asset_tag: u8) -> bool {
    asset_tag == ASSET_TAG_DRIFT
}

/// Helper function for constraint validation - checks if asset tag is valid for Solend operations
pub fn is_solend_asset_tag(asset_tag: u8) -> bool {
    asset_tag == ASSET_TAG_SOLEND
}

/// Helper function for constraint validation - checks if asset tag is valid for JupLend operations
pub fn is_juplend_asset_tag(asset_tag: u8) -> bool {
    asset_tag == ASSET_TAG_JUPLEND
}

/// Helper function - checks if asset tag is an integration type (Kamino, Drift, Solend, or JupLend)
/// These integrations share a position limit due to their 3-account-per-position overhead
pub fn is_integration_asset_tag(asset_tag: u8) -> bool {
    matches!(
        asset_tag,
        ASSET_TAG_KAMINO | ASSET_TAG_DRIFT | ASSET_TAG_SOLEND | ASSET_TAG_JUPLEND
    )
}

/// Errors if `amount` of the bank's token is worth less than the configured minimum, then charges
/// the flat fee from `fee_payer`. Returns the fee in lamports.
#[allow(clippy::too_many_arguments)]
pub fn charge_position_transfer<'info>(
    fee_state: &FeeState,
    group: &MarginfiGroup,
    bank_key: &Pubkey,
    bank: &Bank,
    clock: &Clock,
    remaining_accounts: &'info [AccountInfo<'info>],
    amount: I80F48,
    fee_payer: AccountInfo<'info>,
    global_fee_wallet: AccountInfo<'info>,
    system_program: &Program<'info, System>,
) -> MarginfiResult<u32> {
    check_eq!(
        global_fee_wallet.key(),
        group.fee_state_cache.global_fee_wallet,
        MarginfiError::InvalidGlobalFeeWallet
    );
    let min_value_usd_cents = match fee_state.position_transfer_min_value_usd_cents {
        0 => DEFAULT_POSITION_TRANSFER_MIN_VALUE_USD_CENTS,
        cents => cents,
    };
    let fee = match fee_state.position_transfer_fee {
        0 => DEFAULT_POSITION_TRANSFER_FEE_LAMPORTS,
        fee => fee,
    };

    let price =
        fetch_asset_price_for_bank_low_bias(bank_key, bank, clock, remaining_accounts, false)?;
    let usd_value = calc_value(amount, price, bank.get_balance_decimals(), None)?;
    check!(
        usd_value >= I80F48::from_num(min_value_usd_cents) / I80F48::from_num(100),
        MarginfiError::InvalidPositionTransferAmount
    );

    anchor_lang::system_program::transfer(
        CpiContext::new(
            system_program.key(),
            anchor_lang::system_program::Transfer {
                from: fee_payer,
                to: global_fee_wallet,
            },
        ),
        u64::from(fee),
    )?;
    Ok(fee)
}

/// Records withdrawal outflow on bank-level rate limiter and validates against
/// group-level rate limits (read-only). Emits a `RateLimitFlowEvent` for the
/// delegate flow admin to aggregate off-chain and update the group
/// rate limiter via
/// `update_group_rate_limiter`.
pub fn record_withdrawal_outflow(
    group_rate_limit_enabled: bool,
    native_amount: u64,
    balance_amount: u64,
    price: I80F48,
    bank: &mut Bank,
    group: &MarginfiGroup,
    group_key: Pubkey,
    bank_key: Pubkey,
    marginfi_account: &MarginfiAccount,
    clock: &Clock,
) -> MarginfiResult<()> {
    // Rate limiting tracks net outflow; skip for flashloan/liquidation/deleverage flows.
    if !should_skip_rate_limit(marginfi_account.account_flags) {
        if bank.rate_limiter.is_enabled() {
            bank.rate_limiter
                .try_record_outflow(native_amount, clock.unix_timestamp)?;
        }

        // Group-level rate limiting: read-only validation + event emission.
        // The admin aggregates events off-chain and calls update_group_rate_limiter.
        if group_rate_limit_enabled {
            check!(price > I80F48::ZERO, MarginfiError::InvalidRateLimitPrice);

            let value = calc_value(
                I80F48::from_num(balance_amount),
                price,
                bank.get_balance_decimals(),
                None,
            )?;
            if group.rate_limiter.hourly.is_enabled() {
                let remaining = group
                    .rate_limiter
                    .hourly
                    .effective_remaining_capacity(clock.unix_timestamp);
                if value.to_num::<i64>() > remaining {
                    return Err(MarginfiError::GroupHourlyRateLimitExceeded.into());
                }
            }
            if group.rate_limiter.daily.is_enabled() {
                let remaining = group
                    .rate_limiter
                    .daily
                    .effective_remaining_capacity(clock.unix_timestamp);
                if value.to_num::<i64>() > remaining {
                    return Err(MarginfiError::GroupDailyRateLimitExceeded.into());
                }
            }

            emit!(RateLimitFlowEvent {
                group: group_key,
                bank: bank_key,
                mint: bank.mint,
                flow_direction: 0, // outflow
                native_amount,
                mint_decimals: bank.mint_decimals,
                current_timestamp: clock.unix_timestamp,
            });
        }
    }
    Ok(())
}

/// Records deposit inflow on bank-level rate limiter and emits a `RateLimitFlowEvent`
/// for the delegate flow admin to aggregate off-chain and update the
/// group rate limiter via
/// `update_group_rate_limiter`.
pub fn record_deposit_inflow(
    bank: &mut Bank,
    group: &MarginfiGroup,
    group_key: Pubkey,
    bank_key: Pubkey,
    account_flags: u64,
    amount: u64,
    clock: &Clock,
) -> MarginfiResult<()> {
    // Rate limiting tracks net outflow; inflows release capacity.
    if !should_skip_rate_limit(account_flags) {
        if bank.rate_limiter.is_enabled() {
            bank.rate_limiter
                .record_inflow(amount, clock.unix_timestamp);
        }

        if group.rate_limiter.is_enabled() {
            emit!(RateLimitFlowEvent {
                group: group_key,
                bank: bank_key,
                mint: bank.mint,
                flow_direction: 1, // inflow
                native_amount: amount,
                mint_decimals: bank.mint_decimals,
                current_timestamp: clock.unix_timestamp,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{validate_asset_tags, validate_bank_state, InstructionKind};
    use crate::MarginfiError;
    use bytemuck::Zeroable;
    use marginfi_type_crate::constants::{
        ASSET_TAG_DEFAULT, ASSET_TAG_DRIFT, ASSET_TAG_KAMINO, ASSET_TAG_SOL, ASSET_TAG_SOLEND,
        ASSET_TAG_STAKED,
    };
    use marginfi_type_crate::types::{Bank, BankOperationalState, MarginfiAccount};

    fn bank_with_tag(asset_tag: u8) -> Bank {
        let mut bank = Bank::zeroed();
        bank.config.asset_tag = asset_tag;
        bank
    }

    fn account_with_tag(asset_tag: u8) -> MarginfiAccount {
        let mut account = MarginfiAccount::zeroed();
        account.lending_account.balances[0].active = 1;
        account.lending_account.balances[0].bank_asset_tag = asset_tag;
        account
    }

    fn account_with_tags(asset_tags: &[u8]) -> MarginfiAccount {
        let mut account = MarginfiAccount::zeroed();
        for (idx, tag) in asset_tags.iter().enumerate() {
            account.lending_account.balances[idx].active = 1;
            account.lending_account.balances[idx].bank_asset_tag = *tag;
        }
        account
    }

    #[test]
    fn staked_blocks_kamino() {
        let bank = bank_with_tag(ASSET_TAG_KAMINO);
        let account = account_with_tag(ASSET_TAG_STAKED);
        let result = validate_asset_tags(&bank, &account);
        assert_eq!(
            result.err().unwrap(),
            MarginfiError::AssetTagMismatch.into()
        );
    }

    #[test]
    fn staked_blocks_drift() {
        let bank = bank_with_tag(ASSET_TAG_DRIFT);
        let account = account_with_tag(ASSET_TAG_STAKED);
        let result = validate_asset_tags(&bank, &account);
        assert_eq!(
            result.err().unwrap(),
            MarginfiError::AssetTagMismatch.into()
        );
    }

    #[test]
    fn staked_blocks_solend() {
        let bank = bank_with_tag(ASSET_TAG_SOLEND);
        let account = account_with_tag(ASSET_TAG_STAKED);
        let result = validate_asset_tags(&bank, &account);
        assert_eq!(
            result.err().unwrap(),
            MarginfiError::AssetTagMismatch.into()
        );
    }

    #[test]
    fn staked_blocks_default_like_inverse_cases() {
        let bank = bank_with_tag(ASSET_TAG_STAKED);

        let account = account_with_tag(ASSET_TAG_KAMINO);
        let result = validate_asset_tags(&bank, &account);
        assert_eq!(
            result.err().unwrap(),
            MarginfiError::AssetTagMismatch.into()
        );

        let account = account_with_tag(ASSET_TAG_DRIFT);
        let result = validate_asset_tags(&bank, &account);
        assert_eq!(
            result.err().unwrap(),
            MarginfiError::AssetTagMismatch.into()
        );

        let account = account_with_tag(ASSET_TAG_SOLEND);
        let result = validate_asset_tags(&bank, &account);
        assert_eq!(
            result.err().unwrap(),
            MarginfiError::AssetTagMismatch.into()
        );
    }

    #[test]
    fn staked_blocks_default() {
        let bank = bank_with_tag(ASSET_TAG_DEFAULT);
        let account = account_with_tag(ASSET_TAG_STAKED);
        let result = validate_asset_tags(&bank, &account);
        assert_eq!(
            result.err().unwrap(),
            MarginfiError::AssetTagMismatch.into()
        );

        let bank = bank_with_tag(ASSET_TAG_STAKED);
        let account = account_with_tag(ASSET_TAG_DEFAULT);
        let result = validate_asset_tags(&bank, &account);
        assert_eq!(
            result.err().unwrap(),
            MarginfiError::AssetTagMismatch.into()
        );
    }

    #[test]
    fn sol_and_staked_can_coexist() {
        let bank = bank_with_tag(ASSET_TAG_SOL);
        let account = account_with_tags(&[ASSET_TAG_STAKED, ASSET_TAG_SOL]);
        assert!(validate_asset_tags(&bank, &account).is_ok());

        let bank = bank_with_tag(ASSET_TAG_STAKED);
        let account = account_with_tags(&[ASSET_TAG_SOL]);
        assert!(validate_asset_tags(&bank, &account).is_ok());
    }

    #[test]
    fn default_like_tags_can_coexist_with_each_other_and_sol() {
        let account = account_with_tags(&[
            ASSET_TAG_DEFAULT,
            ASSET_TAG_KAMINO,
            ASSET_TAG_DRIFT,
            ASSET_TAG_SOLEND,
            ASSET_TAG_SOL,
        ]);

        let bank = bank_with_tag(ASSET_TAG_DEFAULT);
        assert!(validate_asset_tags(&bank, &account).is_ok());

        let bank = bank_with_tag(ASSET_TAG_KAMINO);
        assert!(validate_asset_tags(&bank, &account).is_ok());

        let bank = bank_with_tag(ASSET_TAG_DRIFT);
        assert!(validate_asset_tags(&bank, &account).is_ok());

        let bank = bank_with_tag(ASSET_TAG_SOLEND);
        assert!(validate_asset_tags(&bank, &account).is_ok());
    }

    fn bank_in_state(state: BankOperationalState) -> Bank {
        let mut bank = Bank::zeroed();
        bank.config.operational_state = state;
        bank
    }

    fn circuit_broken_bank(pre_break_state: BankOperationalState) -> Bank {
        let mut bank = bank_in_state(BankOperationalState::CircuitBroken);
        bank.cb_pre_break_state = pre_break_state as u8;
        bank
    }

    #[test]
    fn escrow_return_kind_fails_only_if_paused_or_uninitialized() {
        let kind = InstructionKind::FailsInPausedButNotKilledState;
        let cases = [
            (
                BankOperationalState::Paused,
                Some(MarginfiError::BankPaused),
            ),
            (BankOperationalState::Operational, None),
            (BankOperationalState::ReduceOnly, None),
            (BankOperationalState::KilledByBankruptcy, None),
            (
                BankOperationalState::Uninitialized,
                Some(MarginfiError::BankUninitialized),
            ),
            (BankOperationalState::ReduceOnlyWithBorrowingPower, None),
        ];
        for (state, error) in cases {
            let expected = error.map(anchor_lang::error::Error::from);
            let broken = circuit_broken_bank(state);
            assert_eq!(
                validate_bank_state(&bank_in_state(state), kind, true).err(),
                expected
            );
            assert_eq!(validate_bank_state(&broken, kind, true).err(), expected);
            assert_eq!(
                validate_bank_state(&broken, kind, false).err(),
                Some(MarginfiError::BankCircuitBreakerHalted.into())
            );
        }
    }

    #[test]
    fn killed_bank_fails_every_other_kind() {
        let state = BankOperationalState::KilledByBankruptcy;
        for kind in [
            InstructionKind::Unrestricted,
            InstructionKind::FailsInReduceState,
            InstructionKind::FailsInPausedState,
            InstructionKind::FailsIfPausedOrReduceState,
        ] {
            for bank in [bank_in_state(state), circuit_broken_bank(state)] {
                assert_eq!(
                    validate_bank_state(&bank, kind, true).err(),
                    Some(MarginfiError::BankKilledByBankruptcy.into())
                );
            }
        }
    }
}
