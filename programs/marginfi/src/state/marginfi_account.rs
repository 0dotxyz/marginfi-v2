use super::price::{OraclePriceFeedAdapter, PriceAdapter};
use crate::{
    allocator::{heap_pos, heap_restore},
    check, check_eq,
    constants::PROGRAM_VERSION,
    debug, live, math_error,
    prelude::{MarginfiError, MarginfiResult},
    state::bank::BankImpl,
    state::premium::{
        BalancePremiumImpl, PremiumScratch, PremiumScratchEntry, SCRATCH_ASSET, SCRATCH_LIABILITY,
        SCRATCH_PREMIUM_ACTIVE, SCRATCH_UNPRICEABLE,
    },
    utils::{is_integration_asset_tag, NumTraitsWithTolerance},
};
use anchor_lang::{
    prelude::*,
    solana_program::instruction::{get_stack_height, TRANSACTION_LEVEL_STACK_HEIGHT},
};
use fixed::types::I80F48;
use marginfi_type_crate::{
    constants::{
        ASSET_TAG_DEFAULT, ASSET_TAG_DRIFT, ASSET_TAG_JUPLEND, ASSET_TAG_KAMINO, ASSET_TAG_SOL,
        ASSET_TAG_SOLEND, ASSET_TAG_STAKED, BANKRUPT_THRESHOLD, BANK_SAME_ASSET_EMODE_ELIGIBLE,
        CIRCUIT_BREAKER_ENABLED, EXP_10_I80F48, JUPLEND_EMERGENCY, KAMINO_MARKET_EMERGENCY,
        MAX_COSTLY_POSITIONS, ORDER_ACTIVE_TAGS, POSITION_BASE_COST,
        POSITION_CIRCUIT_BREAKER_SURCHARGE, POSITION_COST_BUDGET, POSITION_SOMEWHAT_COSTLY,
        POSITION_VERY_COSTLY, PREMIUM_ACTIVE, ZERO_AMOUNT_THRESHOLD,
    },
    types::{
        compute_same_asset_emode_weight, premium_liability_value, reconcile_emode_configs,
        u32_to_basis, Balance, BalanceSide, Bank, BankOperationalState, CollateralEquity,
        EmodeConfig, HealthCache, HealthPriceMode, LendingAccount, LiquidationPriceCache,
        MarginfiAccount, MarginfiGroup, OracleFeedFamily, OraclePriceType,
        OraclePriceWithConfidence, OracleSetup, PriceBias, ReceivershipCacheOrigin,
        ReconciledEmodeConfig, RequirementType, RiskTier, ACCOUNT_DISABLED, ACCOUNT_FROZEN,
        ACCOUNT_IN_FLASHLOAN, ACCOUNT_IN_ORDER_EXECUTION, ACCOUNT_IN_REBALANCE,
        ACCOUNT_IN_RECEIVERSHIP, BALANCE_CIRCUIT_BREAKER, BALANCE_COST_FLAGS,
        BALANCE_COST_INITIALIZED, BALANCE_SOMEWHAT_COSTLY, BALANCE_VERY_COSTLY,
    },
};
use std::{
    cmp::{max, min},
    collections::BTreeSet,
};

/// Stamps a health cache whose health computations all succeeded: sets `timestamp`,
/// `program_version` and `ENGINE_OK`, and derives `ORACLE_OK` from `internal_err`. Call only after
/// every health computation the instruction ran into `cache` has succeeded. `pulse_health`, which
/// records engine failures instead of reverting, sets its flags itself.
/// * Errors if no `*_COMPUTED` flag (set by `get_health_components`) is set: a cache that holds no
///   computed components must never be stamped `ENGINE_OK`.
///
/// Use [`commit_health_cache`] to write the result; only the start and end of receivership, which
/// write while the account is in receivership, call this directly.
pub(crate) fn finalize_health_cache(cache: &mut HealthCache, now: i64) -> MarginfiResult {
    check!(
        cache.is_computed(RequirementType::Initial)
            || cache.is_computed(RequirementType::Maintenance)
            || cache.is_computed(RequirementType::Equity),
        MarginfiError::InternalLogicError,
        "Health cache has no computed components"
    );
    cache.timestamp = now;
    cache.program_version = PROGRAM_VERSION;
    cache.set_engine_ok(true);
    // A pass that succeeds can still have valued a stale asset oracle at zero; it records why.
    cache.set_oracle_ok(cache.internal_err == 0);
    Ok(())
}

/// Finalizes `cache` (see [`finalize_health_cache`]) and writes it to the account, clearing any
/// receivership-start provenance. Every health cache writer except `pulse_health` and the start and
/// end of receivership goes through here.
/// * Inside a flashloan, does nothing: risk checks are skipped there, so the pass computed nothing.
///   End flashloan clears the flag first and writes the cache for the final balances.
/// * Errors inside receivership: replacing the start-of-receivership cache would make the end of
///   the receivership fail, so fail at the write that would cause it instead.
pub(crate) fn commit_health_cache(
    marginfi_account: &mut MarginfiAccount,
    mut cache: HealthCache,
    now: i64,
) -> MarginfiResult {
    if marginfi_account.get_flag(ACCOUNT_IN_FLASHLOAN) {
        return Ok(());
    }
    check!(
        !marginfi_account.get_flag(ACCOUNT_IN_RECEIVERSHIP),
        MarginfiError::UnexpectedLiquidationState,
        "Only the start and end of receivership may write the health cache during it"
    );
    finalize_health_cache(&mut cache, now)?;
    marginfi_account.set_health_cache(cache);
    Ok(())
}

/// Returns the number of remaining accounts required for a bank (bank account + oracle/venue accounts).
///
/// Account counts by oracle setup and asset tag:
/// - `Fixed`: 1 (bank only)
/// - `FixedKamino`: 2 (bank + reserve)
/// - `FixedDrift`: 2 (bank + spot market)
/// - `FixedJuplend`: 2 (bank + lending state)
/// - `ASSET_TAG_STAKED`: 5 (bank + oracle + lst_mint + stake_pool + onramp)
/// - `ASSET_TAG_KAMINO` / `ASSET_TAG_DRIFT` / `ASSET_TAG_SOLEND` / `ASSET_TAG_JUPLEND`: 3 (bank + oracle + reserve)
/// - `ASSET_TAG_DEFAULT` / `ASSET_TAG_SOL`: 2 (bank + oracle)
pub fn get_remaining_accounts_per_bank(bank: &Bank) -> MarginfiResult<usize> {
    match bank.config.oracle_setup {
        OracleSetup::Fixed => Ok(1),
        // Fixed + Kamino: bank + reserve (no oracle)
        OracleSetup::FixedKamino => Ok(2),
        // Fixed + Drift: bank + spot market (no oracle)
        OracleSetup::FixedDrift => Ok(2),
        // Fixed + JupLend: bank + lending state (no oracle)
        OracleSetup::FixedJuplend => Ok(2),
        // PythMSOL: bank + Pyth + Marinade State
        OracleSetup::PythMSOL => Ok(3),
        // KaminoMSOL / JuplendMSOL: bank + Pyth + reserve/lending + Marinade State
        OracleSetup::KaminoMSOL | OracleSetup::JuplendMSOL => Ok(4),
        // PythLST: bank + Pyth + SPL StakePool
        OracleSetup::PythLST => Ok(3),
        // KaminoLST / JuplendLST: bank + Pyth + reserve/lending + SPL StakePool
        OracleSetup::KaminoLST | OracleSetup::JuplendLST => Ok(4),
        // PTPyth: bank + Pyth + Exponent vault
        OracleSetup::PTPyth => Ok(3),
        // PTFixed: bank + Exponent vault (no base feed, i.e. the token is assumed to be ~= $1)
        OracleSetup::PTFixed => Ok(2),
        // ScopeKamino / ScopeJuplend: bank + Scope feed + reserve/lending
        OracleSetup::ScopeKamino | OracleSetup::ScopeJuplend => Ok(3),
        _ => get_remaining_accounts_per_asset_tag(bank.config.asset_tag),
    }
}

/// 5 for `ASSET_TAG_STAKED` (bank, oracle, lst mint, lst pool, onramp), 2 for most others (bank, oracle), 3
/// for Kamino (bank, oracle, reserve), 1 for Fixed
fn get_remaining_accounts_per_asset_tag(asset_tag: u8) -> MarginfiResult<usize> {
    match asset_tag {
        ASSET_TAG_DEFAULT | ASSET_TAG_SOL => Ok(2),
        ASSET_TAG_KAMINO | ASSET_TAG_DRIFT | ASSET_TAG_SOLEND | ASSET_TAG_JUPLEND => Ok(3),
        ASSET_TAG_STAKED => Ok(5),
        _ => err!(MarginfiError::AssetTagMismatch),
    }
}

pub trait MarginfiAccountImpl {
    fn initialize(&mut self, group: Pubkey, authority: Pubkey, current_timestamp: u64);
    fn set_flag(&mut self, flag: u64, msg: bool);
    fn unset_flag(&mut self, flag: u64, msg: bool);
    fn get_flag(&self, flag: u64) -> bool;
    fn defers_health_to_end_instruction(&self) -> bool;
    fn increment_active_orders(&mut self) -> MarginfiResult;
    fn decrement_active_orders(&mut self) -> MarginfiResult;
    fn can_be_closed(&self) -> bool;
    fn sync_indexer_flags(&mut self);
}

/// Checks if a signer is authorized to perform actions on a marginfi account.
///
/// Returns `true` if the signer is authorized, `false` otherwise.
///
/// Authorization rules (checked in order):
/// 1. If `allow_rebalance` is true and the account is in a rebalance → `true` only if the
///    instruction is top-level (not a CPI)
/// 2. If `allow_receivership` is true and the account is in receivership → `true` only for a
///    signer other than the account authority and a stack height of at most 2
/// 3. If `allow_order_execution` is true and the account is in order execution → `true`
/// 4. If the account is frozen → `true` only if signer is the governance admin (the slow authority)
/// 5. Otherwise → `true` only if signer is the account authority
pub fn is_signer_authorized(
    marginfi_account: &MarginfiAccount,
    frozen_account_admin: Pubkey,
    signer: Pubkey,
    allow_receivership: bool,
    allow_order_execution: bool,
    allow_rebalance: bool,
) -> bool {
    // Within a rebalance sandwich, any keeper may drive the withdraw/deposit legs between the user's
    // same-mint banks. Opt-in per caller (only the withdraw/deposit legs pass `true`) so the flag
    // cannot authorize unrelated instructions; bounded by the rebalance start/end value-conservation
    // checks and the exclusive-ix allowlist (only withdraw/deposit + start/end may appear).
    if allow_rebalance && marginfi_account.get_flag(ACCOUNT_IN_REBALANCE) {
        // Defense-in-depth: the allowlist permits only top-level instructions. If an otherwise
        // allowed instruction were somehow reached by CPI, we would reject it here.
        return get_stack_height() == TRANSACTION_LEVEL_STACK_HEIGHT;
    }

    if allow_receivership && marginfi_account.get_flag(ACCOUNT_IN_RECEIVERSHIP) {
        // Tx height is a defense in depth: stack height + 1 are restricted programs already
        return marginfi_account.authority != signer
            && get_stack_height() <= TRANSACTION_LEVEL_STACK_HEIGHT + 1;
    }

    if allow_order_execution && marginfi_account.get_flag(ACCOUNT_IN_ORDER_EXECUTION) {
        return true;
    }

    if marginfi_account.get_flag(ACCOUNT_FROZEN) {
        return frozen_account_admin == signer;
    }

    marginfi_account.authority == signer
}

/// Checks if the account authority is allowed to act on their account based on frozen status.
///
/// Returns `true` if the action is allowed, `false` if blocked.
///
/// Returns `false` when both conditions are met:
/// - The account is frozen
/// - The signer is the account authority
///
/// This is intentionally separate from [`is_signer_authorized`] to return a distinct
/// `AccountFrozen` error in the instruction context  rather than `Unauthorized`.
pub fn account_not_frozen_for_authority(
    marginfi_account: &MarginfiAccount,
    signer: Pubkey,
) -> bool {
    !(marginfi_account.get_flag(ACCOUNT_FROZEN) && marginfi_account.authority == signer)
}

/// Returns `true` if any bank backing an active balance on `marginfi_account` is CB-halted.
/// `remaining_ais` must be the standard bank+oracle layout used by the health computation:
/// one bank account followed by `get_remaining_accounts_per_bank(bank) - 1` venue/oracle
/// accounts per active balance.
pub fn any_balance_bank_is_cb_halted<'info>(
    marginfi_account: &MarginfiAccount,
    remaining_ais: &'info [AccountInfo<'info>],
) -> MarginfiResult<bool> {
    let now = Clock::get()?.unix_timestamp;
    let mut account_index = 0usize;
    for balance in marginfi_account
        .lending_account
        .balances
        .iter()
        .filter(|b| b.is_active())
    {
        let bank_ai = remaining_ais
            .get(account_index)
            .ok_or(MarginfiError::InvalidBankAccount)?;
        let bank_al = AccountLoader::<Bank>::try_from(bank_ai)?;
        let bank = bank_al.load()?;
        check_eq!(
            balance.bank_pk,
            *bank_ai.key,
            MarginfiError::InvalidBankAccount
        );
        // Both a temporal halt and the non-expiring `CircuitBroken` state count as halted.
        if bank.is_cb_halted(now)
            || bank.config.operational_state == BankOperationalState::CircuitBroken
        {
            return Ok(true);
        }
        let num_accounts = get_remaining_accounts_per_bank(&bank)?;
        account_index = account_index.saturating_add(num_accounts);
    }
    Ok(false)
}

/// A deposit is halt-safe only when the account already holds an active balance in the bank.
/// Opening a new balance during a halt would let a liquidatable borrower dust-deposit into an
/// unrelated halted bank, flipping `any_balance_bank_is_cb_halted` and forcing liquidation of
/// the account into the admin-only path.
pub fn deposit_is_halt_safe(marginfi_account: &MarginfiAccount, bank_pk: &Pubkey) -> bool {
    marginfi_account
        .lending_account
        .get_balance_index(bank_pk)
        .is_ok()
}

/// Runs the inline circuit-breaker price gate (`BankImpl::cb_price_gate`) for every CB-enabled
/// bank backing an active balance on `marginfi_account`. Pure read — reverts with
/// `BankCircuitBreakerHalted` if any such bank is currently halted or `CircuitBroken` (a halted
/// bank's price has already been deemed unsafe, so it cannot back a risk-carrying action), or
/// with `CircuitBreakerPriceJump` if any such bank's live oracle price has jumped past the
/// breach threshold. Non-CB banks are skipped, so the common case pays no extra oracle reads.
///
/// Policy (deliberate fail-safe): the gate blocks risk-increasing actions (borrow, risk-carrying
/// withdraw, order execution, and the liquidator's own leg) on any price breach, whether the move
/// is oracle manipulation or genuine volatility, since the breaker cannot distinguish them and
/// erring toward a halt protects solvency. Risk-reducing / risk-neutral actions are intentionally
/// NOT gated so users can always de-risk during a breach: deposits and repayments run no gate, and
/// a liability-free withdraw is treated as halt-safe.
///
/// `remaining_ais` must be the standard bank+oracle layout used by the health computation.
///
/// Use this for Equity valuation, locked liquidation prices, and order execution.
pub fn run_cb_price_gate<'info>(
    marginfi_account: &MarginfiAccount,
    group: &MarginfiGroup,
    remaining_ais: &'info [AccountInfo<'info>],
) -> MarginfiResult<()> {
    run_cb_price_gate_scoped(
        marginfi_account,
        group,
        remaining_ais,
        CbGateLegScope::AllEnabledLegs,
    )
}

/// Skip live price checks for empty balances and collateral with zero Maintenance weight after
/// e-mode boosts. Existing halts still block; liabilities are never skipped.
/// Receivership keeps strict checks because it locks prices for later valuation.
/// Callers must separately check prices used to transfer assets.
pub fn run_cb_price_gate_skip_zero_weight<'info>(
    marginfi_account: &MarginfiAccount,
    group: &MarginfiGroup,
    remaining_ais: &'info [AccountInfo<'info>],
) -> MarginfiResult<()> {
    let scope = if marginfi_account.get_flag(ACCOUNT_IN_RECEIVERSHIP) {
        CbGateLegScope::AllEnabledLegs
    } else {
        CbGateLegScope::SkipZeroWeightLegs
    };
    run_cb_price_gate_scoped(marginfi_account, group, remaining_ais, scope)
}

// Check effective Maintenance weight, including e-mode boosts.
const CB_GATE_ZERO_WEIGHT_REQUIREMENT: RequirementType = RequirementType::Maintenance;

#[derive(Clone, Copy)]
enum CbGateLegScope {
    SkipZeroWeightLegs,
    AllEnabledLegs,
}

fn run_cb_price_gate_scoped<'info>(
    marginfi_account: &MarginfiAccount,
    group: &MarginfiGroup,
    remaining_ais: &'info [AccountInfo<'info>],
    scope: CbGateLegScope,
) -> MarginfiResult<()> {
    let clock = Clock::get()?;

    let mut emode_config_cache: Option<ReconciledEmodeConfig> = None;

    let mut remaining_ais_cursor = 0usize;
    for balance in marginfi_account
        .lending_account
        .balances
        .iter()
        .filter(|b| b.is_active())
    {
        let bank_ai = remaining_ais
            .get(remaining_ais_cursor)
            .ok_or(MarginfiError::InvalidBankAccount)?;
        let bank_al = AccountLoader::<Bank>::try_from(bank_ai)?;
        let bank = bank_al.load()?;
        check_eq!(
            balance.bank_pk,
            *bank_ai.key,
            MarginfiError::InvalidBankAccount
        );

        check!(
            !bank.is_cb_halted(clock.unix_timestamp)
                && bank.config.operational_state != BankOperationalState::CircuitBroken,
            MarginfiError::BankCircuitBreakerHalted
        );

        let accounts_per_bank = get_remaining_accounts_per_bank(&bank)?;
        let oracle_start = remaining_ais_cursor + 1;
        // Skipped banks must still advance the oracle-account cursor.
        remaining_ais_cursor = remaining_ais_cursor.saturating_add(accounts_per_bank);

        if !bank.get_flag(CIRCUIT_BREAKER_ENABLED) {
            continue;
        }

        match scope {
            CbGateLegScope::SkipZeroWeightLegs => {
                if cb_gate_can_skip_leg(
                    marginfi_account,
                    group,
                    remaining_ais,
                    balance,
                    &bank,
                    &mut emode_config_cache,
                ) {
                    continue;
                }
            }
            CbGateLegScope::AllEnabledLegs => {
                // Validate all legs; don't skip any
            }
        }

        let oracle_end = oracle_start + accounts_per_bank - 1;
        require_gte!(
            remaining_ais.len(),
            oracle_end,
            MarginfiError::WrongNumberOfOracleAccounts
        );
        let oracle_ais = &remaining_ais[oracle_start..oracle_end];
        // The breaker tracks the multiplier-adjusted price (see `cb_observation`), so the gate
        // must compare against the same effective price.
        let (_, cache_price) = OraclePriceFeedAdapter::get_price_and_confidence_and_cache_of_type(
            &bank,
            oracle_ais,
            &clock,
            OraclePriceType::RealTime,
        )?;
        bank.cb_price_gate(cache_price.cb_observation()?)?;
    }
    Ok(())
}

fn reconcile_emode_config_releasing_heap<'info>(
    marginfi_account: &MarginfiAccount,
    group: &MarginfiGroup,
    remaining_ais: &'info [AccountInfo<'info>],
) -> ReconciledEmodeConfig {
    let heap_checkpoint = heap_pos();
    let same_asset_leverage =
        same_asset_leverage_for_requirement(CB_GATE_ZERO_WEIGHT_REQUIREMENT, group);
    let config = EmodeConfigIterator::new(
        &marginfi_account.lending_account,
        remaining_ais,
        false,
        CB_GATE_ZERO_WEIGHT_REQUIREMENT,
        same_asset_leverage,
        None,
    )
    .reconcile();
    heap_restore(heap_checkpoint);
    config
}

fn cb_gate_can_skip_leg<'info>(
    marginfi_account: &MarginfiAccount,
    group: &MarginfiGroup,
    remaining_ais: &'info [AccountInfo<'info>],
    balance: &Balance,
    bank: &Bank,
    emode_config_cache: &mut Option<ReconciledEmodeConfig>,
) -> bool {
    match balance.get_side() {
        None => return true, // Exact withdrawals can leave an empty active slot.
        Some(BalanceSide::Liabilities) => return false,
        Some(BalanceSide::Assets) => {}
    }
    if bank.config.risk_tier == RiskTier::Isolated {
        return true;
    }
    if I80F48::from(bank.config.asset_weight_maint) > I80F48::ZERO {
        return false;
    }
    let emode = emode_config_cache.get_or_insert_with(|| {
        reconcile_emode_config_releasing_heap(marginfi_account, group, remaining_ais)
    });
    has_zero_effective_asset_weight(balance, bank, CB_GATE_ZERO_WEIGHT_REQUIREMENT, emode)
}

impl MarginfiAccountImpl for MarginfiAccount {
    /// Set the initial data for the marginfi account.
    fn initialize(&mut self, group: Pubkey, authority: Pubkey, current_timestamp: u64) {
        self.authority = authority;
        self.group = group;
        self.emissions_destination_account = Pubkey::default();
        self.migrated_from = Pubkey::default();
        self.last_update = current_timestamp;
        self.migrated_to = Pubkey::default();
        self.indexer_flags.is_empty = 1;
        // Seed activity flags so freshly-created accounts aren't immediately eligible for the
        // permissionless close path before the first pulse.
        self.indexer_flags.was_active_30d = 1;
        self.indexer_flags.was_active_60d = 1;
        self.active_orders = 0;
    }

    fn set_flag(&mut self, flag: u64, msg: bool) {
        if msg {
            msg!("Setting account flag {:b}", flag);
        }
        self.account_flags |= flag;
    }

    fn unset_flag(&mut self, flag: u64, msg: bool) {
        if msg {
            msg!("Unsetting account flag {:b}", flag);
        }
        self.account_flags &= !flag;
    }

    fn get_flag(&self, flag: u64) -> bool {
        self.account_flags & flag != 0
    }

    /// True while an outer instruction defers the account's health check to the end of the
    /// transaction: receivership, order execution, and auto-rebalance.
    fn defers_health_to_end_instruction(&self) -> bool {
        self.get_flag(ACCOUNT_IN_RECEIVERSHIP | ACCOUNT_IN_ORDER_EXECUTION | ACCOUNT_IN_REBALANCE)
    }

    fn increment_active_orders(&mut self) -> MarginfiResult {
        // Note: Sanity check, expected to be unreachable, as this vastly exceeds max theoretical
        // orders one account can open.
        check!(
            self.active_orders < u8::MAX,
            MarginfiError::IllegalAction,
            "Too many active orders"
        );
        self.active_orders += 1;
        Ok(())
    }

    fn decrement_active_orders(&mut self) -> MarginfiResult {
        self.active_orders = self.active_orders.saturating_sub(1);
        Ok(())
    }

    fn can_be_closed(&self) -> bool {
        let is_disabled = self.get_flag(ACCOUNT_DISABLED);
        let is_in_flashloan = self.get_flag(ACCOUNT_IN_FLASHLOAN);
        let is_in_receivership = self.get_flag(ACCOUNT_IN_RECEIVERSHIP);
        let is_frozen = self.get_flag(ACCOUNT_FROZEN);
        let only_has_empty_balances = self.lending_account.balances.iter().all(|balance| {
            let liability_shares: I80F48 = balance.liability_shares.into();
            balance.get_side().is_none() && liability_shares <= I80F48::ZERO
        });

        !is_disabled
            && only_has_empty_balances
            && !is_in_flashloan
            && !is_in_receivership
            && !is_frozen
    }

    fn sync_indexer_flags(&mut self) {
        self.indexer_flags
            .sync_balance_derived(&self.lending_account.balances);
        self.indexer_flags.mark_active_now();
        // Repaying the last liability clears the tag. Inside a receivership the tag is left for
        // `tag_after_liquidation` at the end.
        if self.indexer_flags.is_lending_only == 1 && !self.get_flag(ACCOUNT_IN_RECEIVERSHIP) {
            self.liquidation_tagged_at = 0;
        }
    }
}

#[derive(Debug)]
pub enum BalanceIncreaseType {
    Any,
    RepayOnly,
    DepositOnly,
    BypassDepositLimit,
}

#[derive(Debug)]
pub enum BalanceDecreaseType {
    WithdrawOnly,
    BorrowOnly,
    BypassBorrowLimit,
}

#[inline]
fn apply_price_bias(price: OraclePriceWithConfidence, bias: PriceBias) -> MarginfiResult<I80F48> {
    let price = match bias {
        PriceBias::Low => price
            .price
            .checked_sub(price.confidence)
            .ok_or_else(math_error!()),
        PriceBias::High => price
            .price
            .checked_add(price.confidence)
            .ok_or_else(math_error!()),
    }?;
    Ok(price)
}

pub struct BankAccountWithCache<'a, 'info> {
    bank: AccountLoader<'info, Bank>,
    balance: &'a Balance,
}

impl<'info> BankAccountWithCache<'_, 'info> {
    pub fn load<'a>(
        lending_account: &'a LendingAccount,
        remaining_ais: &'info [AccountInfo<'info>],
    ) -> MarginfiResult<Vec<BankAccountWithCache<'a, 'info>>> {
        let mut account_index = 0;
        let active_balance_count = lending_account
            .balances
            .iter()
            .filter(|balance| balance.is_active())
            .count();
        let banks_only = remaining_ais.len() == active_balance_count;

        let mut result = Vec::with_capacity(active_balance_count);
        for balance in lending_account
            .balances
            .iter()
            .filter(|balance| balance.is_active())
        {
            let Some(bank_ai) = remaining_ais.get(account_index) else {
                msg!("Ran out of remaining accounts at {:?}", account_index);
                return err!(MarginfiError::InvalidBankAccount);
            };
            let bank_al = AccountLoader::<Bank>::try_from(bank_ai)?;
            let bank = bank_al.load()?;

            let num_accounts = if banks_only {
                1
            } else {
                get_remaining_accounts_per_bank(&bank)?
            };
            check_eq!(
                balance.bank_pk,
                *bank_ai.key,
                MarginfiError::InvalidBankAccount
            );

            if !banks_only {
                let end_idx = account_index + num_accounts;
                require_gte!(
                    remaining_ais.len(),
                    end_idx,
                    MarginfiError::WrongNumberOfOracleAccounts
                );
            }

            account_index += num_accounts;

            result.push(BankAccountWithCache {
                bank: bank_al.clone(),
                balance,
            });
        }

        Ok(result)
    }

    fn write_liquidation_price_cache_from(
        &self,
        liq_cache: &LiquidationPriceCache,
        index: usize,
    ) -> MarginfiResult<()> {
        let mut bank = self.bank.load_mut()?;
        let zero_price = OraclePriceWithConfidence {
            price: I80F48::ZERO,
            confidence: I80F48::ZERO,
            source_time: 0,
        };
        let price_rt = liq_cache
            .get_price(OraclePriceType::RealTime, index)
            .unwrap_or(zero_price);
        let price_twap = liq_cache
            .get_price(OraclePriceType::TimeWeighted, index)
            .unwrap_or(zero_price);

        bank.cache.liquidation_price_rt = price_rt.price.into();
        bank.cache.liquidation_price_rt_confidence = price_rt.confidence.into();
        bank.cache.liquidation_price_twap = price_twap.price.into();
        bank.cache.liquidation_price_twap_confidence = price_twap.confidence.into();
        bank.cache.set_liquidation_price_cache_locked();

        Ok(())
    }

    #[inline]
    pub fn is_empty(&self, side: BalanceSide) -> bool {
        self.balance.is_empty(side)
    }
}

pub(crate) fn write_liquidation_price_cache_from<'info>(
    marginfi_account: &MarginfiAccount,
    remaining_ais: &'info [AccountInfo<'info>],
    liq_cache: &LiquidationPriceCache,
) -> MarginfiResult<()> {
    let bank_accounts_with_cache =
        BankAccountWithCache::load(&marginfi_account.lending_account, remaining_ais)?;
    for (i, bank_account) in bank_accounts_with_cache.iter().enumerate() {
        bank_account.write_liquidation_price_cache_from(liq_cache, i)?;
    }
    Ok(())
}

fn get_cached_price_with_confidence(
    bank: &Bank,
    requirement_type: RequirementType,
) -> OraclePriceWithConfidence {
    match requirement_type.get_oracle_price_type() {
        OraclePriceType::RealTime => OraclePriceWithConfidence {
            price: bank.cache.liquidation_price_rt.into(),
            confidence: bank.cache.liquidation_price_rt_confidence.into(),
            // Cached prices are used for risk-engine math, not CB detection — source_time is
            // meaningful only inside `update_circuit_breaker`.
            source_time: 0,
        },
        OraclePriceType::TimeWeighted => OraclePriceWithConfidence {
            price: bank.cache.liquidation_price_twap.into(),
            confidence: bank.cache.liquidation_price_twap_confidence.into(),
            source_time: 0,
        },
    }
}

#[inline(always)]
fn calc_weighted_asset_value_cached_standalone(
    balance: &Balance,
    bank: &Bank,
    requirement_type: RequirementType,
    price_with_confidence: OraclePriceWithConfidence,
    reconciled_emode_config: &ReconciledEmodeConfig,
) -> MarginfiResult<(I80F48, I80F48, I80F48)> {
    match bank.config.risk_tier {
        RiskTier::Collateral => {
            if matches!(
                (bank.cb_effective_operational_state(), requirement_type),
                (
                    BankOperationalState::Paused | BankOperationalState::ReduceOnly,
                    RequirementType::Initial
                )
            ) {
                debug!("Paused/ReduceOnly bank assets worth 0 for Initial margin");
                return Ok((I80F48::ZERO, I80F48::ZERO, I80F48::ZERO));
            }

            let mut asset_weight = bank.get_asset_weight(requirement_type, reconciled_emode_config);

            let lower_price = apply_price_bias(price_with_confidence, PriceBias::Low)?;

            let premium_price = price_with_confidence.price;

            // Defense in depth: no current production path uses cached Initial health.
            if matches!(requirement_type, RequirementType::Initial)
                && match bank.config.asset_tag {
                    ASSET_TAG_JUPLEND => bank.get_flag(JUPLEND_EMERGENCY),
                    // The cached path cannot check the Kamino reserve's own emergency state.
                    ASSET_TAG_KAMINO => bank.get_flag(KAMINO_MARKET_EMERGENCY),
                    _ => false,
                }
            {
                return Ok((I80F48::ZERO, lower_price, price_with_confidence.price));
            }

            if matches!(requirement_type, RequirementType::Initial) {
                if let Some(discount) = bank.maybe_get_asset_weight_init_discount(lower_price)? {
                    asset_weight = asset_weight
                        .checked_mul(discount)
                        .ok_or_else(math_error!())?;
                }
            }
            let value = calc_value(
                bank.get_asset_amount(balance.asset_shares.into())?,
                lower_price,
                bank.get_balance_decimals(),
                Some(asset_weight),
            )?;

            Ok((value, lower_price, premium_price))
        }
        RiskTier::Isolated => Ok((I80F48::ZERO, I80F48::ZERO, I80F48::ZERO)),
    }
}

#[inline(always)]
fn calc_weighted_liab_value_cached_standalone(
    balance: &Balance,
    bank: &Bank,
    requirement_type: RequirementType,
    price_with_confidence: OraclePriceWithConfidence,
) -> MarginfiResult<(I80F48, I80F48)> {
    let liability_weight = bank
        .config
        .get_weight(requirement_type, BalanceSide::Liabilities);

    let higher_price = apply_price_bias(price_with_confidence, PriceBias::High)?;

    let value = calc_value(
        bank.get_liability_amount(balance.liability_shares.into())?,
        higher_price,
        bank.get_balance_decimals(),
        Some(liability_weight),
    )?;

    Ok((value, higher_price))
}

/// Projected premium (materialized + pending) as a weighted USD liability value. Zero for
/// asset/empty balances, non-premium banks, and zero-priced positions.
#[inline(always)]
fn calc_premium_liab_value(
    balance: &Balance,
    bank: &Bank,
    requirement_type: RequirementType,
    price: I80F48,
    now: u64,
) -> MarginfiResult<I80F48> {
    Ok(
        premium_liability_value(balance, bank, requirement_type, price, now)
            .ok_or_else(math_error!())?,
    )
}

/// Record a balance into the premium scratch during the health loop.
///
/// `premium_price` is the unbiased oracle price for this asset. No risk weights;
/// ReduceOnly always counts; isolated never does. Unpriceable legs
/// weigh zero and keep the scratch incomplete (`err_code` / `unpriceable_leg`).
#[inline(always)]
fn collect_premium_scratch_entry(
    scratch: &mut PremiumScratch,
    balance: &Balance,
    bank: &Bank,
    premium_price: I80F48,
    balance_index: usize,
    unpriceable: bool,
) -> MarginfiResult {
    match balance.get_side() {
        Some(BalanceSide::Assets) => {
            let usd_value = if premium_price > I80F48::ZERO
                && !matches!(bank.config.risk_tier, RiskTier::Isolated)
                && I80F48::from(bank.config.asset_weight_maint) > I80F48::ZERO
            {
                calc_value(
                    bank.get_asset_amount(balance.asset_shares.into())?,
                    premium_price,
                    bank.get_balance_decimals(),
                    None,
                )?
            } else {
                I80F48::ZERO
            };
            let mut flags = SCRATCH_ASSET;
            if unpriceable {
                flags |= SCRATCH_UNPRICEABLE;
            }
            scratch.push(PremiumScratchEntry {
                value: usd_value,
                activated_at: 0,
                premium_tag: bank.premium_tag,
                balance_index: balance_index as u8,
                flags,
            });
        }
        Some(BalanceSide::Liabilities) => {
            let mut flags = SCRATCH_LIABILITY;
            if bank.get_flag(PREMIUM_ACTIVE) {
                flags |= SCRATCH_PREMIUM_ACTIVE;
            }
            scratch.push(PremiumScratchEntry {
                value: bank.get_liability_amount(balance.liability_shares.into())?,
                activated_at: bank.premium_activated_at,
                premium_tag: bank.premium_tag,
                balance_index: balance_index as u8,
                flags,
            });
        }
        _ => {}
    }
    Ok(())
}

#[inline(always)]
fn calc_weighted_value_cached_for_balance(
    balance: &Balance,
    bank: &Bank,
    requirement_type: RequirementType,
    price_with_confidence: OraclePriceWithConfidence,
    reconciled_emode_config: &ReconciledEmodeConfig,
) -> MarginfiResult<(I80F48, I80F48, I80F48, I80F48)> {
    match balance.get_side() {
        Some(side) => match side {
            BalanceSide::Assets => {
                let (value, price, premium_price) = calc_weighted_asset_value_cached_standalone(
                    balance,
                    bank,
                    requirement_type,
                    price_with_confidence,
                    reconciled_emode_config,
                )?;
                Ok((value, I80F48::ZERO, price, premium_price))
            }
            BalanceSide::Liabilities => {
                let (value, price) = calc_weighted_liab_value_cached_standalone(
                    balance,
                    bank,
                    requirement_type,
                    price_with_confidence,
                )?;
                Ok((I80F48::ZERO, value, price, I80F48::ZERO))
            }
        },
        None => Ok((I80F48::ZERO, I80F48::ZERO, I80F48::ZERO, I80F48::ZERO)),
    }
}

/// Adds a balance to the collateral equity `totals`: `asset_val`, its Equity asset value, and its
/// value at `price_rt`, the real-time price the maintenance pass recorded for it at start.
#[inline(always)]
fn collect_collateral_equity_value(
    totals: &mut CollateralEquity,
    balance: &Balance,
    bank: &Bank,
    reconciled_emode_config: &ReconciledEmodeConfig,
    price_rt: OraclePriceWithConfidence,
    asset_val: I80F48,
    now: u64,
) -> MarginfiResult {
    let (asset_val_rt, liab_val_rt, price, _) = calc_weighted_value_cached_for_balance(
        balance,
        bank,
        RequirementType::Equity,
        price_rt,
        reconciled_emode_config,
    )?;
    let liab_premium_val_rt =
        calc_premium_liab_value(balance, bank, RequirementType::Equity, price, now)?;
    totals.collateral_value_equity = totals
        .collateral_value_equity
        .checked_add(asset_val)
        .ok_or_else(math_error!())?;
    totals.collateral_value_equity_rt = totals
        .collateral_value_equity_rt
        .checked_add(asset_val_rt)
        .ok_or_else(math_error!())?;
    totals.liability_value_equity_rt = totals
        .liability_value_equity_rt
        .checked_add(liab_val_rt)
        .ok_or_else(math_error!())?
        .checked_add(liab_premium_val_rt)
        .ok_or_else(math_error!())?;
    Ok(())
}

/// Calculate the value of an asset, given its quantity with a decimal exponent, and a price with a decimal exponent, and an optional weight.
#[inline]
pub fn calc_value(
    amount: I80F48,
    price: I80F48,
    mint_decimals: u8,
    weight: Option<I80F48>,
) -> MarginfiResult<I80F48> {
    if amount == I80F48::ZERO {
        return Ok(I80F48::ZERO);
    }

    let scaling_factor = EXP_10_I80F48[mint_decimals as usize];

    let weighted_asset_amount = if let Some(weight) = weight {
        amount.checked_mul(weight).unwrap()
    } else {
        amount
    };

    #[cfg(target_os = "solana")]
    debug!(
        "weighted_asset_qt: {}, price: {}, expo: {}",
        weighted_asset_amount, price, mint_decimals
    );

    let value = weighted_asset_amount
        .checked_mul(price)
        .ok_or_else(math_error!())?
        .checked_div(scaling_factor)
        .ok_or_else(math_error!())?;

    Ok(value)
}

#[inline]
pub fn calc_amount(value: I80F48, price: I80F48, mint_decimals: u8) -> MarginfiResult<I80F48> {
    let scaling_factor = EXP_10_I80F48[mint_decimals as usize];

    let qt = value
        .checked_mul(scaling_factor)
        .ok_or_else(math_error!())?
        .checked_div(price)
        .ok_or_else(math_error!())?;

    Ok(qt)
}

// =============================================================================
// RISK ENGINE - HEAP-EFFICIENT HEALTH CALCULATION
// =============================================================================
//
// These functions provide the core risk engine functionality for marginfi accounts.
// They calculate account health, validate liquidation conditions, and enforce
// risk constraints.
//
// ## Public API
//
// - `check_account_init_health`     - Validates health after risky actions (borrow/withdraw)
// - `check_pre_liquidation_condition_and_get_account_health` - Pre-liquidation validation
// - `check_post_liquidation_condition_and_get_account_health` - Post-liquidation validation
// - `check_account_bankrupt`        - Bankruptcy condition check
// - `get_health_components`         - Core health calculation (assets vs liabilities)
//
// ## Heap Reuse Optimization
//
// All functions use the custom allocator's heap reuse feature (heap_pos/heap_restore)
// to process positions one at a time, keeping peak heap usage low. This enables
// support for up to 16 positions (MAX_LENDING_ACCOUNT_BALANCES) without exceeding
// the default 32 KiB heap limit or requiring requestHeapFrame.
//
// See allocator.rs for details on the heap reuse mechanism.
// =============================================================================

// -----------------------------------------------------------------------------
// Internal Helpers
// -----------------------------------------------------------------------------

/// Iterator that yields each liability balance's `EmodeConfig` from a lending account while
/// folding the same-asset accumulators in a single pass. Each `EmodeConfig` is ~400 bytes, so
/// yielding one at a time keeps peak stack usage manageable across the 16-position limit.
///
/// When `same_asset_leverage` is `Some`, `next()` also tracks the shared liability mint and the
/// running lowest liability-side weight; for initial health it also tracks the lowest maintenance
/// liability weight so the synthesized initial weight can be capped at the maintenance weight.
/// The post-iteration `reconcile()` folds those into the returned `ReconciledEmodeConfig`.
struct EmodeConfigIterator<'a, 'info> {
    lending_account: &'a LendingAccount,
    remaining_ais: &'info [AccountInfo<'info>],
    balance_index: usize,
    account_index: usize,
    banks_only: bool,
    requirement_type: RequirementType,
    same_asset_leverage: Option<I80F48>,
    same_asset_maint_leverage: Option<I80F48>,
    shared_mint: Option<Pubkey>,
    shared_oracle_key: Option<Pubkey>,
    shared_feed_family: Option<OracleFeedFamily>,
    shared_fixed_price: Option<I80F48>,
    lowest_liab_weight: Option<I80F48>,
    lowest_maint_liab_weight: Option<I80F48>,
    same_asset_invalid: bool,
}

impl<'a, 'info> EmodeConfigIterator<'a, 'info> {
    fn new(
        lending_account: &'a LendingAccount,
        remaining_ais: &'info [AccountInfo<'info>],
        banks_only: bool,
        requirement_type: RequirementType,
        same_asset_leverage: Option<I80F48>,
        same_asset_maint_leverage: Option<I80F48>,
    ) -> Self {
        Self {
            lending_account,
            remaining_ais,
            balance_index: 0,
            account_index: 0,
            banks_only,
            requirement_type,
            same_asset_leverage,
            same_asset_maint_leverage,
            shared_mint: None,
            shared_oracle_key: None,
            shared_feed_family: None,
            shared_fixed_price: None,
            lowest_liab_weight: None,
            lowest_maint_liab_weight: None,
            same_asset_invalid: false,
        }
    }

    /// Drives the iterator to completion via `reconcile_emode_configs`, then folds any tracked
    /// same-asset state into the reconciled config when same-asset emode is active and all active
    /// liabilities shared a single mint.
    fn reconcile(mut self) -> ReconciledEmodeConfig {
        let requirement_type = self.requirement_type;
        let mut reconciled = reconcile_emode_configs(&mut self, requirement_type);
        if let (
            Some(leverage),
            false,
            Some(mint),
            Some(oracle_key),
            Some(feed_family),
            Some(fixed_price),
            Some(liab_weight),
        ) = (
            self.same_asset_leverage,
            self.same_asset_invalid,
            self.shared_mint,
            self.shared_oracle_key,
            self.shared_feed_family,
            self.shared_fixed_price,
            self.lowest_liab_weight,
        ) {
            reconciled.same_asset.mint = mint;
            reconciled.same_asset.oracle_key = oracle_key;
            reconciled.same_asset.feed_family = Some(feed_family);
            reconciled.same_asset.fixed_price = fixed_price;
            let mut asset_weight = compute_same_asset_emode_weight(leverage, liab_weight);
            if let Some(maint_leverage) = self.same_asset_maint_leverage {
                // A missing maintenance minimum must not grant an initial same-asset boost.
                let maint_liab_weight = self.lowest_maint_liab_weight.unwrap_or(I80F48::ZERO);
                let maint_weight =
                    compute_same_asset_emode_weight(maint_leverage, maint_liab_weight);
                asset_weight = min(asset_weight, maint_weight);
            }
            reconciled.same_asset.asset_weight = asset_weight;
        }
        reconciled
    }
}

impl<'a, 'info> Iterator for EmodeConfigIterator<'a, 'info> {
    type Item = EmodeConfig;

    fn next(&mut self) -> Option<Self::Item> {
        while self.balance_index < self.lending_account.balances.len() {
            let balance = &self.lending_account.balances[self.balance_index];

            if !balance.is_active() {
                self.balance_index += 1;
                continue;
            }

            let bank_ai = self.remaining_ais.get(self.account_index)?;
            let bank_al = AccountLoader::<Bank>::try_from(bank_ai).ok()?;
            let bank = bank_al.load().ok()?;

            if balance.bank_pk != *bank_ai.key {
                return None;
            }

            let num_accounts = if self.banks_only {
                1
            } else {
                get_remaining_accounts_per_bank(&bank).ok()?
            };

            self.account_index += num_accounts;
            self.balance_index += 1;

            if !balance.is_empty(BalanceSide::Liabilities) {
                if self.same_asset_leverage.is_some() && !self.same_asset_invalid {
                    let liab_weight = bank
                        .config
                        .get_weight(self.requirement_type, BalanceSide::Liabilities);
                    if !update_reconciled_same_asset_config(
                        &mut self.shared_mint,
                        &mut self.shared_oracle_key,
                        &mut self.shared_feed_family,
                        &mut self.shared_fixed_price,
                        &mut self.lowest_liab_weight,
                        &bank,
                        bank.mint,
                        liab_weight,
                    ) {
                        self.same_asset_invalid = true;
                    } else if self.same_asset_maint_leverage.is_some() {
                        let maint_liab_weight = bank
                            .config
                            .get_weight(RequirementType::Maintenance, BalanceSide::Liabilities);
                        if self
                            .lowest_maint_liab_weight
                            .is_none_or(|lowest| maint_liab_weight < lowest)
                        {
                            self.lowest_maint_liab_weight = Some(maint_liab_weight);
                        }
                    }
                }
                return Some(bank.emode.emode_config);
            }
        }
        None
    }
}

fn same_asset_leverage_for_requirement(
    requirement_type: RequirementType,
    group: &MarginfiGroup,
) -> Option<I80F48> {
    let leverage = match requirement_type {
        RequirementType::Initial => u32_to_basis(group.same_asset_emode_init_leverage),
        RequirementType::Maintenance => u32_to_basis(group.same_asset_emode_maint_leverage),
        RequirementType::Equity => return None,
    };

    (leverage > I80F48::ONE).then_some(leverage)
}

/// Folds one liability mint/weight into the running same-asset accumulators.
/// Returns `false` when any liability bank is ineligible, uses an integration pricing setup,
/// lacks a feed family (fixed-price, deprecated, or unset oracle setup), is missing an oracle
/// key, or diverges from a previously seen mint/oracle-key/feed-family triple. Callers must stop
/// folding on `false`.
#[allow(clippy::too_many_arguments)]
fn update_reconciled_same_asset_config(
    shared_mint: &mut Option<Pubkey>,
    shared_oracle_key: &mut Option<Pubkey>,
    shared_feed_family: &mut Option<OracleFeedFamily>,
    shared_fixed_price: &mut Option<I80F48>,
    lowest_liab_weight: &mut Option<I80F48>,
    bank: &Bank,
    mint: Pubkey,
    liab_weight: I80F48,
) -> bool {
    // Same-asset e-mode deliberately allows integration banks on the collateral side: their
    // exchange-rate multiplier represents redemption-value risk. They must never establish the
    // liability side, however, because that would make independently moving multipliers appear
    // price-equivalent. Do not rely on `asset_tag` here; it is an admin-configurable field.
    //
    // The native multiplier setups (mSOL / LST / PT) are admissible on the same footing as
    // `StakedWithPythPush`: each has its own feed family, so a liability of that family can only
    // pair with collateral of the same family, mint, and `oracle_keys[0]`, pinning both sides to
    // one multiplier source. Their `Kamino*` / `Juplend*` wrappers stay excluded.
    if !matches!(
        bank.config.oracle_setup,
        OracleSetup::PythPushOracle
            | OracleSetup::SwitchboardPull
            | OracleSetup::StakedWithPythPush
            | OracleSetup::PythMSOL
            | OracleSetup::PythLST
            | OracleSetup::PTPyth
    ) {
        *lowest_liab_weight = None;
        return false;
    }

    let feed_family = match bank.config.oracle_setup.feed_family() {
        Some(family) if bank.get_flag(BANK_SAME_ASSET_EMODE_ELIGIBLE) => family,
        _ => {
            *lowest_liab_weight = None;
            return false;
        }
    };
    if bank.config.oracle_keys[0] == Pubkey::default() {
        *lowest_liab_weight = None;
        return false;
    }

    let oracle_key = bank.config.oracle_keys[0];
    let fixed_price: I80F48 = bank.config.fixed_price.into();
    match shared_mint {
        Some(existing_mint)
            if *existing_mint != mint
                || shared_oracle_key.as_ref() != Some(&oracle_key)
                || shared_feed_family.as_ref() != Some(&feed_family)
                || shared_fixed_price.as_ref() != Some(&fixed_price) =>
        {
            *lowest_liab_weight = None;
            false
        }
        Some(_) => {
            if lowest_liab_weight.is_none_or(|existing| liab_weight < existing) {
                *lowest_liab_weight = Some(liab_weight);
            }
            true
        }
        None => {
            *shared_mint = Some(mint);
            *shared_oracle_key = Some(oracle_key);
            *shared_feed_family = Some(feed_family);
            *shared_fixed_price = Some(fixed_price);
            *lowest_liab_weight = Some(liab_weight);
            true
        }
    }
}

// -----------------------------------------------------------------------------
// Public API - Risk Engine Functions
// -----------------------------------------------------------------------------

/// Calculates account health components with heap reuse optimization.
///
/// This function processes each balance position one at a time, using heap
/// checkpoints to recycle memory between positions. This keeps peak heap
/// usage low enough to handle up to 16 positions without `requestHeapFrame`.
///
/// ## Memory Pattern
///
/// Without heap reuse: O(N) heap where N = number of positions
/// With heap reuse: O(1) heap (memory recycled per position)
///
/// ## Parameters
///
/// - `marginfi_account`: The account to calculate health for
/// - `group`: The group whose same-asset auto-emode settings apply to this account
/// - `remaining_ais`: Remaining accounts containing banks and oracles
/// - `requirement_type`: Initial, Maintenance, or Equity requirement
/// - `health_cache`: Optional cache to populate with results
/// - `premium_scratch`: Optional collector for premium snapshot recompute data (see
///   `update_premium_snapshots`)
///
/// ## Returns
///
/// (total_assets, total_liabilities) weighted according to requirement_type. Liabilities of
/// premium-active banks include the position's projected variable-borrow premium.
pub fn get_health_components<'info>(
    marginfi_account: &MarginfiAccount,
    group: &MarginfiGroup,
    remaining_ais: &'info [AccountInfo<'info>],
    requirement_type: RequirementType,
    health_cache: &mut Option<&mut HealthCache>,
    price_mode: HealthPriceMode<'_>,
    premium_scratch: &mut Option<&mut PremiumScratch>,
) -> MarginfiResult<(I80F48, I80F48)> {
    get_health_components_with_spot(
        marginfi_account,
        group,
        remaining_ais,
        requirement_type,
        health_cache,
        price_mode,
        premium_scratch,
        &mut None,
    )
}

/// An account's value at spot prices, collected in the same pass as a valuation at the EMA (an
/// Initial health pass, or the Equity value of an order's balances). Each balance keeps that
/// pass's weights, e-mode and zero-value rules (Paused/ReduceOnly banks, collateral without
/// borrow power, unusable oracles), but is priced at the Pyth spot price instead of its EMA.
///
/// * The spot price is read exactly as a Maintenance read reads it: moved by its confidence band,
///   capped at 5% of the price, and rejected past the bank's `oracle_max_confidence`. Collateral
///   whose spot price is rejected counts zero (and leaves the totals incomplete): it could not be
///   liquidated against either. A debt whose spot price is rejected counts at its EMA value and
///   leaves the totals incomplete and `liability_unpriced`: they are then no bound at all, and a
///   check that relies on them must reject.
/// * The `total_asset_value_init_limit` discount is left out. Maintenance health never applies it,
///   so Initial spot totals stay a lower bound on Maintenance health at spot.
/// * Feeds with a single price (Switchboard, Scope, fixed) use it for both.
#[derive(Default)]
pub struct SpotTotals {
    pub assets: I80F48,
    pub liabilities: I80F48,
    /// Some balance could not be priced at spot: the totals are not a full valuation. Anything
    /// that needs every balance at spot (clearing a liquidation tag, bounding an order's executor)
    /// checks this alone.
    pub incomplete: bool,
    /// Some debt could not be priced at spot and counts at its EMA value instead, so the totals
    /// may overstate health. Implies `incomplete`. When only collateral went unpriced (counted
    /// zero) the totals are still a lower bound on health, which a check that tolerates
    /// `incomplete` (Initial health at spot) relies on: such a check must reject on this flag.
    pub liability_unpriced: bool,
    /// The pass reached its end, so the totals cover every balance.
    pub computed: bool,
}

impl SpotTotals {
    /// Adds one balance's [`SpotLeg`]. `premium_val` is the liability's projected premium in the
    /// EMA valuation, scaled to spot the same way as the liability.
    #[inline(always)]
    fn add_leg(
        &mut self,
        leg: &SpotLeg,
        balance: &Balance,
        bank: &Bank,
        requirement_type: RequirementType,
        premium_val: I80F48,
        now: u64,
    ) -> MarginfiResult {
        let spot_premium_val = match leg.liability_scale {
            SpotScale::Same => premium_val,
            SpotScale::Ratio(spot, ema) => {
                scale_to_spot(premium_val, spot, ema).ok_or_else(math_error!())?
            }
            SpotScale::Price(price) => {
                calc_premium_liab_value(balance, bank, requirement_type, price, now)?
            }
        };
        self.incomplete |= leg.unpriced || leg.liability_unpriced;
        self.liability_unpriced |= leg.liability_unpriced;
        self.assets = self
            .assets
            .checked_add(leg.asset_value)
            .ok_or_else(math_error!())?;
        self.liabilities = self
            .liabilities
            .checked_add(leg.liability_value)
            .ok_or_else(math_error!())?
            .checked_add(spot_premium_val)
            .ok_or_else(math_error!())?;
        Ok(())
    }
}

/// How a balance's value at spot follows from its value at the EMA.
#[derive(Default, Clone, Copy)]
enum SpotScale {
    /// A feed with a single price: the values are the same
    #[default]
    Same,
    /// Scale by `spot / ema`, both biased raw prices sharing the feed's exponent (see
    /// `PythPushOraclePriceFeed::biased_spot_and_ema_x100`)
    Ratio(u128, u128),
    /// Value again at this biased spot price, when the ratio would overflow
    Price(I80F48),
}

/// One balance's contribution to [`SpotTotals`].
#[derive(Default)]
struct SpotLeg {
    asset_value: I80F48,
    liability_value: I80F48,
    /// How the liability, and so its premium, was scaled to spot
    liability_scale: SpotScale,
    /// Collateral whose spot price could not be read, counted at zero
    unpriced: bool,
    /// Debt whose spot price could not be read, counted at its EMA value
    liability_unpriced: bool,
}

/// How to value a balance at spot, with both prices moved toward `bias` by their confidence
/// bands. `None` if the spot price is rejected (see
/// `PythPushOraclePriceFeed::biased_spot_and_ema_x100`).
#[inline(always)]
fn spot_scale(
    price_feed: &OraclePriceFeedAdapter,
    bias: PriceBias,
    oracle_max_confidence: u32,
) -> Option<SpotScale> {
    match price_feed {
        OraclePriceFeedAdapter::PythPushOracle(feed) => feed
            .biased_spot_and_ema_x100(bias, oracle_max_confidence)
            .map(|(spot, ema)| {
                if spot == ema {
                    SpotScale::Same
                } else {
                    SpotScale::Ratio(spot, ema)
                }
            }),
        _ => Some(SpotScale::Same),
    }
}

/// `value * spot / ema` (rounded down) in integer math on the value's fixed-point bits: a fixed-
/// point division costs far more. Split as `(v / ema) * spot + (v % ema) * spot / ema`, so no
/// intermediate exceeds the result or `ema * spot`. `None` for a negative value or on overflow.
#[inline(always)]
fn scale_to_spot(value: I80F48, spot: u128, ema: u128) -> Option<I80F48> {
    if spot == ema {
        return Some(value);
    }
    let bits = u128::try_from(value.to_bits()).ok()?;
    let scaled = (bits / ema)
        .checked_mul(spot)?
        .checked_add(((bits % ema).checked_mul(spot)?) / ema)?;
    Some(I80F48::from_bits(i128::try_from(scaled).ok()?))
}

/// The biased spot price in fixed point, for a ratio that would overflow [`scale_to_spot`]. Reads
/// exactly as a Maintenance read does.
#[cold]
fn read_spot_price(
    price_feed: &OraclePriceFeedAdapter,
    bias: PriceBias,
    oracle_max_confidence: u32,
) -> MarginfiResult<I80F48> {
    price_feed
        .get_price_and_confidence_of_type(OraclePriceType::RealTime, oracle_max_confidence)
        .and_then(|price| apply_price_bias(price, bias))
}

#[inline(never)]
fn get_health_components_with_spot<'info>(
    marginfi_account: &MarginfiAccount,
    group: &MarginfiGroup,
    remaining_ais: &'info [AccountInfo<'info>],
    requirement_type: RequirementType,
    health_cache: &mut Option<&mut HealthCache>,
    price_mode: HealthPriceMode<'_>,
    premium_scratch: &mut Option<&mut PremiumScratch>,
    spot_totals: &mut Option<&mut SpotTotals>,
) -> MarginfiResult<(I80F48, I80F48)> {
    check!(
        !marginfi_account.get_flag(ACCOUNT_IN_FLASHLOAN),
        MarginfiError::AccountInFlashloan
    );

    let (is_cached, mut liq_cache, mut collateral_equity_left, clock) = match price_mode {
        HealthPriceMode::Live { liq_cache } => (false, liq_cache, None, Clock::get()?),
        // Cached mode is only used on-chain (receivership close), where Clock is available;
        // the timestamp is needed to project pending premium.
        HealthPriceMode::Cached { collateral_equity } => {
            (true, None, collateral_equity, Clock::get()?)
        }
        HealthPriceMode::Client(clock) => (false, None, None, clock),
    };
    check!(
        spot_totals.is_none()
            || (!is_cached && matches!(requirement_type, RequirementType::Initial)),
        MarginfiError::InternalLogicError
    );

    let lending_account = &marginfi_account.lending_account;

    // =========================================================================
    // Phase 1: Reconcile emode configuration (incl. same-asset) with heap reuse
    // =========================================================================

    let same_asset_leverage = same_asset_leverage_for_requirement(requirement_type, group);
    // Initial health also tracks the lowest maintenance liability weight so the synthesized
    // initial same-asset weight can be capped at the maintenance weight.
    let same_asset_maint_leverage = matches!(requirement_type, RequirementType::Initial)
        .then(|| u32_to_basis(group.same_asset_emode_maint_leverage));
    let emode_checkpoint = heap_pos();
    let reconciled_emode_config = EmodeConfigIterator::new(
        lending_account,
        remaining_ais,
        is_cached,
        requirement_type,
        same_asset_leverage,
        same_asset_maint_leverage,
    )
    .reconcile();
    heap_restore(emode_checkpoint);

    // With an empty premium matrix every computable rate is 0 regardless of weights, so the
    // per-leg premium handling (incl. the ReduceOnly-leg derivation) is skipped entirely.
    let price_for_premium = group.premium_settings.entry_count > 0;

    // =========================================================================
    // Phase 2: Calculate health with heap reuse per position
    // =========================================================================

    let mut total_assets: I80F48 = I80F48::ZERO;
    let mut total_liabilities: I80F48 = I80F48::ZERO;
    const NO_INDEX_FOUND: usize = 255;
    let mut first_err_index = NO_INDEX_FOUND;
    let mut account_index = 0usize;

    // Skips the per-balance weight comparison below entirely for accounts no entry can reach.
    let emode_possible = matches!(requirement_type, RequirementType::Maintenance)
        && (reconciled_emode_config.count > 0 || reconciled_emode_config.same_asset.is_enabled());
    let mut collateral_seen = false;
    let mut unboosted_collateral_seen = false;

    // `position_index` is the ordinal among ACTIVE balances (health-cache indexing);
    // `balance_index` is the raw array slot (premium scratch addressing — inactive holes must
    // not shift it).
    let mut position_index = 0usize;
    for (balance_index, balance) in lending_account.balances.iter().enumerate() {
        if !balance.is_active() {
            continue;
        }
        let heap_checkpoint = heap_pos();

        // Load bank
        let bank_ai = remaining_ais
            .get(account_index)
            .ok_or(MarginfiError::InvalidBankAccount)?;
        let bank_al = AccountLoader::<Bank>::try_from(bank_ai)?;
        let bank = bank_al.load()?;

        check_eq!(
            balance.bank_pk,
            *bank_ai.key,
            MarginfiError::InvalidBankAccount
        );

        let num_accounts = if is_cached {
            check!(
                bank.cache.is_liquidation_price_cache_locked(),
                MarginfiError::InternalLogicError
            );
            1
        } else {
            get_remaining_accounts_per_bank(&bank)?
        };

        let mut spot_leg = SpotLeg::default();
        let (asset_val, liab_val, price, err_code, premium_price, premium_leg_unpriceable) =
            if is_cached {
                let (asset_val, liab_val, price, premium_price) =
                    calc_weighted_value_cached_for_balance(
                        balance,
                        &bank,
                        requirement_type,
                        get_cached_price_with_confidence(&bank, requirement_type),
                        &reconciled_emode_config,
                    )?;
                (asset_val, liab_val, price, 0, premium_price, false)
            } else {
                // Load oracle (this is the heap-intensive operation)
                let oracle_ai_idx = account_index + 1;
                let end_idx = oracle_ai_idx + num_accounts - 1;
                require_gte!(
                    remaining_ais.len(),
                    end_idx,
                    MarginfiError::WrongNumberOfOracleAccounts
                );
                let oracle_ais = &remaining_ais[oracle_ai_idx..end_idx];

                // Create oracle adapter (heap allocation happens here)
                let price_adapter_result =
                    OraclePriceFeedAdapter::try_from_bank(&bank, oracle_ais, &clock);

                // Skip premium pricing when no rate can be computed or this leg cannot
                // contribute to the mix.
                let need_premium_price = premium_scratch.is_some()
                    && price_for_premium
                    && matches!(balance.get_side(), Some(BalanceSide::Assets))
                    && !matches!(bank.config.risk_tier, RiskTier::Isolated)
                    && I80F48::from(bank.config.asset_weight_maint) > I80F48::ZERO;

                // Log heap usage per position for measurement/debugging
                // Measured results: Pyth ~64 bytes, Switchboard ~128 bytes per position
                #[cfg(target_os = "solana")]
                {
                    let heap_after_oracle = heap_pos();
                    let _heap_used = heap_after_oracle.saturating_sub(heap_checkpoint);
                    debug!(
                        "HEAP_MEASURE: position={} heap_used={} bytes",
                        position_index, _heap_used
                    );
                }

                // Calculate weighted value for this position
                let (asset_val, liab_val, price, err_code, premium_price) =
                    calc_weighted_value_for_balance(
                        balance,
                        &bank,
                        &price_adapter_result,
                        requirement_type,
                        &reconciled_emode_config,
                        &mut liq_cache,
                        position_index,
                        need_premium_price,
                        spot_totals.is_some().then_some(&mut spot_leg),
                    )?;

                let premium_leg_unpriceable = need_premium_price
                    && (price_adapter_result.is_err() || premium_price <= I80F48::ZERO);
                if premium_leg_unpriceable {
                    if let Some(scratch) = premium_scratch.as_mut() {
                        scratch.unpriceable_leg = true;
                    }
                }
                (
                    asset_val,
                    liab_val,
                    price,
                    err_code,
                    premium_price,
                    premium_leg_unpriceable,
                )
            };

        // Receivership start: mark slots whose collateral backs maintenance health (see
        // `receivership_withdraw_allowed`).
        if let Some(cache) = liq_cache.as_mut() {
            if matches!(requirement_type, RequirementType::Maintenance)
                && !balance.is_empty(BalanceSide::Assets)
                && matches!(bank.config.risk_tier, RiskTier::Collateral)
                && bank.get_asset_weight(requirement_type, &reconciled_emode_config) > I80F48::ZERO
            {
                cache.record_receivership_collateral(balance_index);
            }
        }

        if emode_possible && !balance.is_empty(BalanceSide::Assets) {
            collateral_seen = true;
            if bank.get_asset_weight(requirement_type, &reconciled_emode_config)
                <= bank
                    .config
                    .get_weight(requirement_type, BalanceSide::Assets)
            {
                unboosted_collateral_seen = true;
            }
        }

        // Record error index if applicable
        if err_code != 0 && first_err_index == NO_INDEX_FOUND {
            first_err_index = position_index;
            if let Some(cache) = health_cache.as_mut() {
                // Multiple health passes may share a cache; preserve the first ignored error.
                if cache.internal_err == 0 {
                    cache.err_index = position_index as u8;
                    cache.internal_err = err_code;
                }
            }
        }

        // Update health cache with price
        if let Some(cache) = health_cache.as_mut() {
            if let RequirementType::Initial = requirement_type {
                cache.prices[position_index] = price.to_num::<f64>().to_le_bytes();
            }
        }

        // Project premium into the liability side; collect snapshot-recompute data if requested.
        let now = clock.unix_timestamp as u64;
        let liab_premium_val =
            calc_premium_liab_value(balance, &bank, requirement_type, price, now)?;
        if let Some(scratch) = premium_scratch.as_mut() {
            collect_premium_scratch_entry(
                scratch,
                balance,
                &bank,
                premium_price,
                balance_index,
                premium_leg_unpriceable,
            )?;
        }

        if let Some(totals) = spot_totals.as_mut() {
            // Collateral Initial health skipped for an unusable oracle counts zero at spot too
            totals.incomplete |= err_code != 0;
            totals.add_leg(
                &spot_leg,
                balance,
                &bank,
                requirement_type,
                liab_premium_val,
                now,
            )?;
        }

        // Receivership start: the Equity pass also totals the equity that caps the premium. It
        // counts every liability, and the collateral the maintenance pass marked.
        if let Some(cache) = liq_cache.as_mut() {
            if matches!(requirement_type, RequirementType::Equity)
                && (balance.is_empty(BalanceSide::Assets)
                    || cache.is_receivership_collateral(balance_index))
            {
                if let Some(price_rt) = cache.get_price(OraclePriceType::RealTime, position_index) {
                    collect_collateral_equity_value(
                        cache.collateral_equity_mut(),
                        balance,
                        &bank,
                        &reconciled_emode_config,
                        price_rt,
                        asset_val,
                        now,
                    )?;
                }
            }
        }
        // Receivership end: the same totals over what the account holds now. A price the start
        // did not record is cached as zero.
        if let Some(totals) = collateral_equity_left.as_mut() {
            let price_rt = get_cached_price_with_confidence(&bank, RequirementType::Maintenance);
            if matches!(requirement_type, RequirementType::Equity)
                && (balance.is_empty(BalanceSide::Assets) || balance.is_receivership_collateral())
                && price_rt.price > I80F48::ZERO
            {
                collect_collateral_equity_value(
                    totals,
                    balance,
                    &bank,
                    &reconciled_emode_config,
                    price_rt,
                    asset_val,
                    now,
                )?;
            }
        }

        debug!(
            "Balance {}, assets: {}, liabilities: {} (premium: {})",
            balance.bank_pk, asset_val, liab_val, liab_premium_val
        );

        // Accumulate totals (stack variables, survive heap restore)
        total_assets = total_assets
            .checked_add(asset_val)
            .ok_or_else(math_error!())?;
        total_liabilities = total_liabilities
            .checked_add(liab_val)
            .ok_or_else(math_error!())?
            .checked_add(liab_premium_val)
            .ok_or_else(math_error!())?;

        account_index += num_accounts;
        position_index += 1;
        heap_restore(heap_checkpoint);
    }

    // Only complete if every premium-relevant leg priced cleanly, so a refresh can't be written
    // from a pass that dropped a stale leg. `unpriceable_leg` covers exactly those legs: both
    // Operational stale-skips (which also set `err_code`) and ReduceOnly/Paused soft-zeroes
    // (which don't). Legs the weighting ignores (isolated, zero-weight) can't taint the pass,
    // and neither can any leg under an empty matrix, where every rate is 0 regardless.
    if let Some(scratch) = premium_scratch.as_mut() {
        scratch.complete = !scratch.unpriceable_leg;
    }

    // Update health cache totals
    if let Some(cache) = health_cache.as_mut() {
        match requirement_type {
            RequirementType::Initial => {
                cache.asset_value = total_assets.into();
                cache.liability_value = total_liabilities.into();
            }
            RequirementType::Maintenance => {
                cache.asset_value_maint = total_assets.into();
                cache.liability_value_maint = total_liabilities.into();
                cache.set_emode_boosted(collateral_seen && !unboosted_collateral_seen);
            }
            RequirementType::Equity => {
                cache.asset_value_equity = total_assets.into();
                cache.liability_value_equity = total_liabilities.into();
            }
        }
        cache.set_computed(requirement_type);
    }
    if let Some(totals) = spot_totals.as_mut() {
        totals.computed = true;
    }

    Ok((total_assets, total_liabilities))
}

/// Preserve the existing raw-initial-weight rule while allowing a balance that backed the
/// account's maintenance health at the start of this receivership.
pub fn receivership_withdraw_allowed(
    account: &MarginfiAccount,
    bank_key: &Pubkey,
    bank: &Bank,
) -> bool {
    if !account.get_flag(ACCOUNT_IN_RECEIVERSHIP)
        || I80F48::from(bank.config.asset_weight_init) != I80F48::ZERO
    {
        return true;
    }
    // Defence in depth: markers are rewritten at start and cleared at end, so the start origin is
    // not strictly needed. Requiring it ties a marker to the cache start_receivership stamped.
    // NOTE: any ordinary `set_health_cache` mid-receivership clears that origin, which would make
    // marked zero-weight collateral unseizable again (fails closed).
    let cache = &account.health_cache;
    (cache.has_receivership_origin(ReceivershipCacheOrigin::Liquidation)
        || cache.has_receivership_origin(ReceivershipCacheOrigin::Deleverage))
        && account
            .lending_account
            .get_balance(bank_key)
            .is_some_and(|balance| {
                matches!(balance.get_side(), Some(BalanceSide::Assets))
                    && balance.is_receivership_collateral()
            })
}

/// Returns the total assets and liabilities restricted to the provided set of balance tags.
/// Equivalent to computing the equity health of just the balances with matching tags.
/// * If tags are empty or not found, returns (0, 0, 0, 0)
/// * With `spot`, also totals the same balances at spot prices (see [`SpotTotals`])
pub fn get_tagged_account_health_components<'info>(
    marginfi_account: &MarginfiAccount,
    remaining_ais: &'info [AccountInfo<'info>],
    balance_tags: &[u16],
    spot: &mut Option<&mut SpotTotals>,
) -> MarginfiResult<(I80F48, I80F48, usize, usize)> {
    if balance_tags.is_empty() {
        if let Some(spot) = spot.as_mut() {
            spot.computed = true;
        }
        return Ok((I80F48::ZERO, I80F48::ZERO, 0, 0));
    }

    let lending_account = &marginfi_account.lending_account;
    let clock = Clock::get()?;

    let emode_checkpoint = heap_pos();
    let reconciled_emode_config = EmodeConfigIterator::new(
        lending_account,
        remaining_ais,
        false,
        RequirementType::Equity,
        None,
        None,
    )
    .reconcile();
    heap_restore(emode_checkpoint);

    let requirement_type = RequirementType::Equity;
    let mut total_assets: I80F48 = I80F48::ZERO;
    let mut total_liabilities: I80F48 = I80F48::ZERO;
    let mut asset_count = 0;
    let mut liab_count = 0;

    let mut account_index = 0usize;
    for (position_index, balance) in lending_account
        .balances
        .iter()
        .filter(|b| b.is_active())
        .enumerate()
    {
        let heap_checkpoint = heap_pos();

        let bank_ai = remaining_ais
            .get(account_index)
            .ok_or(MarginfiError::InvalidBankAccount)?;
        let bank_al = AccountLoader::<Bank>::try_from(bank_ai)?;
        let bank = bank_al.load()?;

        check_eq!(
            balance.bank_pk,
            *bank_ai.key,
            MarginfiError::InvalidBankAccount
        );

        let num_accounts = get_remaining_accounts_per_bank(&bank)?;

        if !balance_tags.contains(&balance.tag) {
            account_index += num_accounts;
            heap_restore(heap_checkpoint);
            continue;
        }

        let oracle_ai_idx = account_index + 1;
        let end_idx = oracle_ai_idx + num_accounts - 1;
        require_gte!(
            remaining_ais.len(),
            end_idx,
            MarginfiError::WrongNumberOfOracleAccounts
        );
        let oracle_ais = &remaining_ais[oracle_ai_idx..end_idx];

        let (asset_val, liab_val) = {
            let price_adapter_result =
                OraclePriceFeedAdapter::try_from_bank(&bank, oracle_ais, &clock);

            let mut spot_leg = SpotLeg::default();
            let (asset_val, liab_val, price, _err_code, _premium_price) =
                calc_weighted_value_for_balance(
                    balance,
                    &bank,
                    &price_adapter_result,
                    requirement_type,
                    &reconciled_emode_config,
                    &mut None,
                    position_index,
                    false,
                    spot.is_some().then_some(&mut spot_leg),
                )?;
            let now = clock.unix_timestamp as u64;
            let liab_premium_val =
                calc_premium_liab_value(balance, &bank, requirement_type, price, now)?;
            if let Some(spot) = spot.as_mut() {
                spot.add_leg(
                    &spot_leg,
                    balance,
                    &bank,
                    requirement_type,
                    liab_premium_val,
                    now,
                )?;
            }
            (
                asset_val,
                liab_val
                    .checked_add(liab_premium_val)
                    .ok_or_else(math_error!())?,
            )
        };

        match balance.get_side() {
            Some(BalanceSide::Assets) => asset_count += 1,
            Some(BalanceSide::Liabilities) => liab_count += 1,
            None => {}
        }

        total_assets = total_assets
            .checked_add(asset_val)
            .ok_or_else(math_error!())?;
        total_liabilities = total_liabilities
            .checked_add(liab_val)
            .ok_or_else(math_error!())?;

        account_index += num_accounts;
        heap_restore(heap_checkpoint);
    }
    if let Some(spot) = spot.as_mut() {
        spot.computed = true;
    }

    Ok((total_assets, total_liabilities, asset_count, liab_count))
}

/// Check pre-liquidation condition with heap reuse optimization.
///
/// Uses heap reuse to process positions one at a time, enabling support for accounts
/// with up to 16 positions.
///
/// Returns (account_health, assets, liabilities) if the account is liquidatable.
pub fn check_pre_liquidation_condition_and_get_account_health<'info>(
    marginfi_account: &MarginfiAccount,
    group: &MarginfiGroup,
    remaining_ais: &'info [AccountInfo<'info>],
    liability_bank_pk: Option<&Pubkey>,
    health_cache: &mut Option<&mut HealthCache>,
    price_mode: HealthPriceMode<'_>,
    ignore_healthy: bool,
) -> MarginfiResult<(I80F48, I80F48, I80F48)> {
    check!(
        !marginfi_account.get_flag(ACCOUNT_IN_FLASHLOAN),
        MarginfiError::AccountInFlashloan
    );

    if let Some(bank_pk) = liability_bank_pk {
        let lending_account = &marginfi_account.lending_account;
        let liability_balance = lending_account
            .balances
            .iter()
            .find(|b| b.is_active() && b.bank_pk == *bank_pk)
            .ok_or(MarginfiError::LendingAccountBalanceNotFound)?;

        check!(
            !liability_balance.is_empty(BalanceSide::Liabilities),
            MarginfiError::NoLiabilitiesInLiabilityBank
        );

        check!(
            liability_balance.is_empty(BalanceSide::Assets),
            MarginfiError::AssetsInLiabilityBank
        );
    }

    // Get health components using heap reuse
    let (assets, liabs) = get_health_components(
        marginfi_account,
        group,
        remaining_ais,
        RequirementType::Maintenance,
        health_cache,
        price_mode,
        &mut None,
    )?;

    let account_health = assets.checked_sub(liabs).ok_or_else(math_error!())?;
    let healthy = account_health > I80F48::ZERO;

    if let Some(cache) = health_cache.as_mut() {
        cache.set_healthy(healthy);
    }

    if healthy && !ignore_healthy {
        msg!(
            "pre_liquidation_health: {} ({} - {})",
            account_health,
            assets,
            liabs
        );
        return err!(MarginfiError::HealthyAccount);
    }

    Ok((account_health, assets, liabs))
}

/// Check bankruptcy condition with heap reuse optimization.
///
/// Uses heap reuse to process positions one at a time.
pub fn check_account_bankrupt<'info>(
    marginfi_account: &MarginfiAccount,
    group: &MarginfiGroup,
    remaining_ais: &'info [AccountInfo<'info>],
    health_cache: &mut Option<&mut HealthCache>,
) -> MarginfiResult {
    let (equity_assets, equity_liabs) = get_health_components(
        marginfi_account,
        group,
        remaining_ais,
        RequirementType::Equity,
        health_cache,
        HealthPriceMode::Live { liq_cache: None },
        &mut None,
    )?;

    let has_liabilities = equity_liabs > I80F48::ZERO;
    let below_bankruptcy_threshold = equity_assets < BANKRUPT_THRESHOLD;
    // Disabled accounts stay bankruptable: after one leg is settled, the remaining debt can drop
    // below the leftover (sub-$0.10) collateral, and a disabled account can't repay it.
    let is_bankrupt = has_liabilities
        && below_bankruptcy_threshold
        && (equity_liabs > equity_assets || marginfi_account.get_flag(ACCOUNT_DISABLED));

    if !is_bankrupt {
        return err!(MarginfiError::AccountNotBankrupt);
    }

    Ok(())
}

/// Computes `indexer_flags.has_isolated` from live bank risk tiers and current liabilities.
///
/// Returns 1 iff the account has any isolated-tier liability.
pub fn compute_has_isolated_liability_flag<'info>(
    marginfi_account: &MarginfiAccount,
    remaining_ais: &'info [AccountInfo<'info>],
) -> MarginfiResult<u8> {
    let mut has_isolated_liability = false;
    let mut account_index = 0usize;

    for balance in marginfi_account
        .lending_account
        .balances
        .iter()
        .filter(|b| b.is_active())
    {
        let bank_ai = remaining_ais
            .get(account_index)
            .ok_or(MarginfiError::InvalidBankAccount)?;
        let bank_al = AccountLoader::<Bank>::try_from(bank_ai)?;
        let bank = bank_al.load()?;

        check_eq!(
            balance.bank_pk,
            *bank_ai.key,
            MarginfiError::InvalidBankAccount
        );

        let num_accounts = get_remaining_accounts_per_bank(&bank)?;

        if !balance.is_empty(BalanceSide::Liabilities)
            && bank.config.risk_tier == RiskTier::Isolated
        {
            has_isolated_liability = true;
        }

        account_index += num_accounts;
    }

    Ok(has_isolated_liability as u8)
}

/// Check the isolated-risk-tier constraint (internal helper).
fn check_account_risk_tiers<'info>(
    marginfi_account: &MarginfiAccount,
    remaining_ais: &'info [AccountInfo<'info>],
) -> MarginfiResult {
    let mut isolated_risk_count = 0;
    let mut total_liability_balances = 0;

    let mut account_index = 0usize;
    for balance in marginfi_account
        .lending_account
        .balances
        .iter()
        .filter(|b| b.is_active())
    {
        // Load bank to read risk tier and remaining account count
        let bank_ai = remaining_ais
            .get(account_index)
            .ok_or(MarginfiError::InvalidBankAccount)?;
        let bank_al = AccountLoader::<Bank>::try_from(bank_ai)?;
        let bank = bank_al.load()?;

        check_eq!(
            balance.bank_pk,
            *bank_ai.key,
            MarginfiError::InvalidBankAccount
        );

        let num_accounts = get_remaining_accounts_per_bank(&bank)?;

        if !balance.is_empty(BalanceSide::Liabilities) {
            total_liability_balances += 1;
            if bank.config.risk_tier == RiskTier::Isolated {
                isolated_risk_count += 1;
                if isolated_risk_count > 1 {
                    break;
                }
            }
        }

        account_index += num_accounts;
    }

    check!(
        isolated_risk_count == 0 || total_liability_balances == 1,
        MarginfiError::IsolatedAccountIllegalState
    );

    Ok(())
}

pub fn clear_liquidation_price_cache_locks<'info>(
    marginfi_account: &MarginfiAccount,
    remaining_ais: &'info [AccountInfo<'info>],
) -> MarginfiResult<()> {
    let bank_accounts_with_cache =
        BankAccountWithCache::load(&marginfi_account.lending_account, remaining_ais)?;

    for account in bank_accounts_with_cache.iter() {
        let mut bank = account.bank.load_mut()?;
        bank.cache.clear_liquidation_price_cache_locked();
    }
    Ok(())
}

/// Health check using the heap-reuse health calculator, against `requirement_type`.
///
/// - Skips risk checks when the account is in a flashloan
/// - Enforces isolated-tier constraint
/// - Errors with `reject_error` if health is negative
fn check_account_health<'info>(
    marginfi_account: &MarginfiAccount,
    group: &MarginfiGroup,
    remaining_ais: &'info [AccountInfo<'info>],
    requirement_type: RequirementType,
    reject_error: MarginfiError,
    health_cache: &mut Option<&mut HealthCache>,
    premium_scratch: &mut Option<&mut PremiumScratch>,
    spot_totals: &mut Option<&mut SpotTotals>,
) -> MarginfiResult<(I80F48, I80F48)> {
    if marginfi_account.get_flag(ACCOUNT_IN_FLASHLOAN) {
        // Risk checks are skipped during flashloans
        return Ok((I80F48::ZERO, I80F48::ZERO));
    }

    let (assets, liabs) = get_health_components_with_spot(
        marginfi_account,
        group,
        remaining_ais,
        requirement_type,
        health_cache,
        HealthPriceMode::Live { liq_cache: None },
        premium_scratch,
        spot_totals,
    )?;

    let healthy = assets >= liabs;
    if let Some(cache) = health_cache.as_mut() {
        cache.set_healthy(healthy);
    }

    if !healthy {
        return Err(error!(reject_error));
    }

    check_account_risk_tiers(marginfi_account, remaining_ais)?;
    Ok((assets, liabs))
}

/// Checks Initial health at the EMA. For risk-increasing owner actions that leave the account
/// with debt (`enforce_spot_health`), it also checks Initial health at spot (see [`SpotTotals`]),
/// computed in the same pass, and fails with `OracleMaxSpotEmaSpreadExceeded` if that is
/// negative, or with `OracleMaxConfidenceExceeded` if a debt's spot price was rejected.
/// Liquidators opt out of the spot check, so neither fails them.
///
/// No balance counts for more in the spot totals than in Maintenance health at spot:
/// * bank and e-mode configs keep asset weights `init <= maint` and liability weights
///   `init >= maint`, and same-asset e-mode caps its Initial weight at its Maintenance weight
/// * the Initial-only rules (Paused/ReduceOnly banks, no borrow power, unusable oracles) only
///   count collateral at zero
/// * both price at spot with the same confidence band, capped at 5%; a debt whose spot price is
///   rejected (counted at the EMA in the totals) fails the check instead
///
/// So an account that passes keeps at least the full gap between its Initial and Maintenance
/// weights before it can be liquidated at spot. The same reasoning clears a liquidation tag: when
/// the spot totals are positive and no balance went unpriced, Maintenance health at spot is
/// positive too. Only otherwise does a tagged account run a separate Maintenance pass; if that
/// fails, the tag stays and no error is returned. Inside a flashloan, where risk checks are
/// skipped, nothing is checked and the tag is left alone.
pub fn check_account_init_health_and_clear_tag<'info>(
    marginfi_account: &mut MarginfiAccount,
    group: &MarginfiGroup,
    remaining_ais: &'info [AccountInfo<'info>],
    health_cache: &mut Option<&mut HealthCache>,
    premium_scratch: &mut Option<&mut PremiumScratch>,
    enforce_spot_health: bool,
) -> MarginfiResult {
    if marginfi_account.get_flag(ACCOUNT_IN_FLASHLOAN) {
        // Risk checks are skipped during flashloans
        return Ok(());
    }
    let enforce = enforce_spot_health && marginfi_account.lending_account.has_liabilities();
    let tagged = marginfi_account.liquidation_tagged_at != 0;

    let mut spot = SpotTotals::default();
    check_account_health(
        marginfi_account,
        group,
        remaining_ais,
        RequirementType::Initial,
        MarginfiError::RiskEngineInitRejected,
        health_cache,
        premium_scratch,
        &mut (enforce || tagged).then_some(&mut spot),
    )?;

    // Debt that could not be priced at spot could not be liquidated either: it backs no new risk
    if enforce && spot.liability_unpriced {
        msg!("initial health at spot: a debt's spot price was rejected");
        return err!(MarginfiError::OracleMaxConfidenceExceeded);
    }
    if enforce && spot.assets < spot.liabilities {
        msg!(
            "initial health at spot: assets {:?} < liabilities {:?}",
            spot.assets.to_num::<f64>(),
            spot.liabilities.to_num::<f64>()
        );
        return err!(MarginfiError::OracleMaxSpotEmaSpreadExceeded);
    }

    if !tagged {
        return Ok(());
    }
    // `incomplete` covers unpriced debt too (see `SpotTotals::liability_unpriced`)
    if !spot.incomplete && spot.assets > spot.liabilities {
        marginfi_account.liquidation_tagged_at = 0;
        return Ok(());
    }
    if let Ok((assets, liabs)) = get_health_components(
        marginfi_account,
        group,
        remaining_ais,
        RequirementType::Maintenance,
        &mut None,
        HealthPriceMode::Live { liq_cache: None },
        &mut None,
    ) {
        if assets > liabs {
            marginfi_account.liquidation_tagged_at = 0;
        }
    }
    Ok(())
}

/// Initial health check: errors if initial health is negative.
pub fn check_account_init_health<'info>(
    marginfi_account: &MarginfiAccount,
    group: &MarginfiGroup,
    remaining_ais: &'info [AccountInfo<'info>],
    health_cache: &mut Option<&mut HealthCache>,
    premium_scratch: &mut Option<&mut PremiumScratch>,
) -> MarginfiResult {
    check_account_health(
        marginfi_account,
        group,
        remaining_ais,
        RequirementType::Initial,
        MarginfiError::RiskEngineInitRejected,
        health_cache,
        premium_scratch,
        &mut None,
    )
    .map(|_| ())
}

/// [`check_account_init_health`] that also reports Initial health at spot (see [`SpotTotals`]):
/// sets `SPOT_INIT_UNHEALTHY` in `health_cache` when the account has debt and passes at the EMA
/// but not at spot, or a debt's spot price was rejected: the states in which only the spot check
/// blocks it. Never fails on the spot totals.
pub fn check_account_init_health_and_report_spot<'info>(
    marginfi_account: &MarginfiAccount,
    group: &MarginfiGroup,
    remaining_ais: &'info [AccountInfo<'info>],
    health_cache: &mut Option<&mut HealthCache>,
    premium_scratch: &mut Option<&mut PremiumScratch>,
) -> MarginfiResult {
    let mut spot = SpotTotals::default();
    let result = check_account_health(
        marginfi_account,
        group,
        remaining_ais,
        RequirementType::Initial,
        MarginfiError::RiskEngineInitRejected,
        health_cache,
        premium_scratch,
        &mut marginfi_account
            .lending_account
            .has_liabilities()
            .then_some(&mut spot),
    );
    if let Some(cache) = health_cache.as_mut() {
        cache.set_spot_init_unhealthy(
            result.is_ok()
                && spot.computed
                && (spot.liability_unpriced || spot.assets < spot.liabilities),
        );
    }
    result.map(|_| ())
}

/// Maintenance health check: like [`check_account_init_health`] but against the MAINTENANCE
/// requirement, so the account need only stay non-liquidatable. Used by actions that move existing
/// positions without opening new risk (e.g. an auto-rebalance between same-mint venues), where the
/// stricter initial requirement does not apply.
pub fn check_account_maint_health<'info>(
    marginfi_account: &MarginfiAccount,
    group: &MarginfiGroup,
    remaining_ais: &'info [AccountInfo<'info>],
    health_cache: &mut Option<&mut HealthCache>,
    premium_scratch: &mut Option<&mut PremiumScratch>,
) -> MarginfiResult {
    check_account_health(
        marginfi_account,
        group,
        remaining_ais,
        RequirementType::Maintenance,
        MarginfiError::WorseHealthPostExecution,
        health_cache,
        premium_scratch,
        &mut None,
    )
    .map(|_| ())
}

/// Post-liquidation invariant using the heap-reuse health calculator.
///
/// - Liability bank must still have outstanding liabilities and no assets
/// - Post-maintenance health must remain <= 0
/// - Post-maintenance health must improve relative to pre-liquidation health
pub fn check_post_liquidation_condition_and_get_account_health<'info>(
    marginfi_account: &MarginfiAccount,
    group: &MarginfiGroup,
    remaining_ais: &'info [AccountInfo<'info>],
    bank_pk: &Pubkey,
    pre_liquidation_health: I80F48,
    premium_scratch: &mut Option<&mut PremiumScratch>,
) -> MarginfiResult<I80F48> {
    check!(
        !marginfi_account.get_flag(ACCOUNT_IN_FLASHLOAN),
        MarginfiError::AccountInFlashloan
    );

    let liability_balance = marginfi_account
        .lending_account
        .balances
        .iter()
        .find(|b| b.is_active() && b.bank_pk == *bank_pk)
        .ok_or(MarginfiError::LendingAccountBalanceNotFound)?;

    check!(
        !liability_balance.is_empty(BalanceSide::Liabilities),
        MarginfiError::ExhaustedLiability
    );

    check!(
        liability_balance.is_empty(BalanceSide::Assets),
        MarginfiError::TooSeverePayoff
    );

    let (assets, liabs) = get_health_components(
        marginfi_account,
        group,
        remaining_ais,
        RequirementType::Maintenance,
        &mut None,
        HealthPriceMode::Live { liq_cache: None },
        premium_scratch,
    )?;

    let account_health = assets.checked_sub(liabs).ok_or_else(math_error!())?;

    check!(
        account_health <= I80F48::ZERO,
        MarginfiError::TooSevereLiquidation
    );

    if account_health <= pre_liquidation_health {
        msg!(
            "post_liquidation_health: {} ({} - {}), pre_liquidation_health: {}",
            account_health,
            assets,
            liabs,
            pre_liquidation_health
        );
        return err!(MarginfiError::WorseHealthPostLiquidation);
    };

    Ok(account_health)
}

/// Helper function to calculate weighted value for a single balance.
///
/// Calculates asset or liability value with appropriate weights and price biases. When
/// `need_premium_price` is set (asset legs of premium-relevant accounts only), the returned
/// 5th element is the requirement-typed price for the premium scratch — derived from the same
/// normalization pass as the health price, so it costs ~nothing extra.
///
/// With `spot`, also values the balance for [`SpotTotals`] from the same oracle read and amount.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn calc_weighted_value_for_balance(
    balance: &Balance,
    bank: &Bank,
    price_adapter_result: &MarginfiResult<OraclePriceFeedAdapter>,
    requirement_type: RequirementType,
    reconciled_emode_config: &ReconciledEmodeConfig,
    liq_cache: &mut Option<&mut LiquidationPriceCache>,
    position_index: usize,
    need_premium_price: bool,
    spot: Option<&mut SpotLeg>,
) -> MarginfiResult<(I80F48, I80F48, I80F48, u32, I80F48)> {
    match balance.get_side() {
        Some(side) => match side {
            BalanceSide::Assets => {
                let (value, price, premium_price, err_code) = calc_weighted_asset_value_standalone(
                    balance,
                    bank,
                    price_adapter_result,
                    requirement_type,
                    reconciled_emode_config,
                    liq_cache,
                    position_index,
                    need_premium_price,
                    spot,
                )?;
                Ok((value, I80F48::ZERO, price, err_code, premium_price))
            }
            BalanceSide::Liabilities => {
                let (value, price) = calc_weighted_liab_value_standalone(
                    balance,
                    bank,
                    price_adapter_result,
                    requirement_type,
                    liq_cache,
                    position_index,
                    spot,
                )?;
                Ok((I80F48::ZERO, value, price, 0, I80F48::ZERO))
            }
        },
        None => Ok((I80F48::ZERO, I80F48::ZERO, I80F48::ZERO, 0, I80F48::ZERO)),
    }
}

fn has_zero_effective_asset_weight(
    balance: &Balance,
    bank: &Bank,
    requirement: RequirementType,
    emode: &ReconciledEmodeConfig,
) -> bool {
    if !matches!(balance.get_side(), Some(BalanceSide::Assets)) {
        return false;
    }

    bank.config.risk_tier == RiskTier::Isolated
        || bank.get_asset_weight(requirement, emode) == I80F48::ZERO
}

fn read_premium_price_zero_if_unavailable(
    feed: &OraclePriceFeedAdapter,
    price_type: OraclePriceType,
    need_premium_price: bool,
) -> I80F48 {
    if !need_premium_price {
        return I80F48::ZERO;
    }
    // Keep the permissive confidence check, but leave its haircut out of the premium mix.
    feed.get_price_and_confidence_of_type(price_type, u32::MAX)
        .map(|price| price.price)
        .unwrap_or(I80F48::ZERO)
}

/// Calculate weighted asset value (standalone version for heap reuse). Returns
/// `(value, health_price, premium_price, oracle_err_code)`. With `spot`, also records the value
/// [`SpotTotals`] counts: zero wherever this valuation is zero.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn calc_weighted_asset_value_standalone(
    balance: &Balance,
    bank: &Bank,
    price_adapter_result: &MarginfiResult<OraclePriceFeedAdapter>,
    requirement_type: RequirementType,
    reconciled_emode_config: &ReconciledEmodeConfig,
    liq_cache: &mut Option<&mut LiquidationPriceCache>,
    position_index: usize,
    need_premium_price: bool,
    spot: Option<&mut SpotLeg>,
) -> MarginfiResult<(I80F48, I80F48, I80F48, u32)> {
    match bank.config.risk_tier {
        RiskTier::Collateral => {
            // Paused/ReduceOnly banks should not be counted as collateral for Initial checks —
            // for HEALTH. The premium scratch still counts this collateral, so its unhaircutted
            // price is derived even on this early exit.
            if matches!(
                (bank.cb_effective_operational_state(), requirement_type),
                (
                    BankOperationalState::Paused | BankOperationalState::ReduceOnly,
                    RequirementType::Initial
                )
            ) {
                debug!("Paused/ReduceOnly bank assets worth 0 for Initial margin");
                // Health never prices this leg; derive its unbiased premium price here.
                let premium_price = match price_adapter_result {
                    Ok(feed) => read_premium_price_zero_if_unavailable(
                        feed,
                        requirement_type.get_oracle_price_type(),
                        need_premium_price,
                    ),
                    // Err: caller marks `unpriceable_leg`; zero weight is never consumed.
                    Err(_) => I80F48::ZERO,
                };
                return Ok((I80F48::ZERO, I80F48::ZERO, premium_price, 0));
            }

            // Determine asset weight (bank default, cross-asset e-mode, or same-asset e-mode)
            let mut asset_weight = bank.get_asset_weight(requirement_type, reconciled_emode_config);

            // Captured liquidation prices must stay valid.
            let may_soft_zero_unusable_oracle = asset_weight == I80F48::ZERO && liq_cache.is_none();

            // Extract error code if oracle failed
            let oracle_err_code = match price_adapter_result {
                Ok(_) => 0,
                Err(e) => crate::errors::extract_anchor_error_code(e),
            };

            // Ignore oracle load failures for Initial health or zero-weight collateral.
            if price_adapter_result.is_err()
                && (matches!(requirement_type, RequirementType::Initial)
                    || may_soft_zero_unusable_oracle)
            {
                debug!("Skipping unusable oracle");
                return Ok((I80F48::ZERO, I80F48::ZERO, I80F48::ZERO, oracle_err_code));
            }

            let price_feed = price_adapter_result
                .as_ref()
                .map_err(|_| error!(MarginfiError::from(oracle_err_code)))?;

            // Worth nothing for new borrows, but keeps Maintenance value for liquidation. As with
            // Paused/ReduceOnly above, the premium scratch still counts this collateral.
            if !price_feed.has_borrow_power()
                && matches!(requirement_type, RequirementType::Initial)
            {
                debug!("Bank without borrow power is worth 0 for Initial margin");
                let premium_price = read_premium_price_zero_if_unavailable(
                    price_feed,
                    requirement_type.get_oracle_price_type(),
                    need_premium_price,
                );
                return Ok((I80F48::ZERO, I80F48::ZERO, premium_price, 0));
            }

            let oracle_price_type = requirement_type.get_oracle_price_type();
            let price_result = price_feed
                .get_price_and_confidence_of_type(
                    oracle_price_type,
                    bank.config.oracle_max_confidence,
                )
                .and_then(|price| {
                    let lower_price = apply_price_bias(price, PriceBias::Low)?;
                    Ok((price, lower_price))
                });
            let (price_with_confidence, lower_price) = match price_result {
                Ok(prices) => prices,
                Err(err) if may_soft_zero_unusable_oracle => {
                    let oracle_err_code = crate::errors::extract_anchor_error_code(&err);
                    let premium_price = read_premium_price_zero_if_unavailable(
                        price_feed,
                        oracle_price_type,
                        need_premium_price,
                    );
                    return Ok((I80F48::ZERO, I80F48::ZERO, premium_price, oracle_err_code));
                }
                Err(err) => return Err(err),
            };
            if let Some(cache) = liq_cache.as_mut() {
                cache.record(requirement_type, position_index, price_with_confidence);
            }
            // Confidence haircuts must not change the premium collateral mix.
            let premium_price = if need_premium_price {
                price_with_confidence.price
            } else {
                I80F48::ZERO
            };

            // Spot totals leave the discount out (see `SpotTotals`)
            let undiscounted_weight = asset_weight;

            // Apply initial discount if applicable
            if matches!(requirement_type, RequirementType::Initial) {
                if let Some(discount) = bank.maybe_get_asset_weight_init_discount(lower_price)? {
                    asset_weight = asset_weight
                        .checked_mul(discount)
                        .ok_or_else(math_error!())?;
                }
            }

            let amount = bank.get_asset_amount(balance.asset_shares.into())?;
            let decimals = bank.get_balance_decimals();
            let value = calc_value(amount, lower_price, decimals, Some(asset_weight))?;

            if let Some(spot) = spot {
                let undiscounted_value = if undiscounted_weight == asset_weight {
                    value
                } else {
                    calc_value(amount, lower_price, decimals, Some(undiscounted_weight))?
                };
                let value_at =
                    |price: I80F48| calc_value(amount, price, decimals, Some(undiscounted_weight));
                let max_confidence = bank.config.oracle_max_confidence;
                spot.asset_value = match spot_scale(price_feed, PriceBias::Low, max_confidence) {
                    Some(SpotScale::Same) => undiscounted_value,
                    Some(SpotScale::Ratio(spot_price, ema_price)) => {
                        match scale_to_spot(undiscounted_value, spot_price, ema_price) {
                            Some(spot_value) => spot_value,
                            None => value_at(read_spot_price(
                                price_feed,
                                PriceBias::Low,
                                max_confidence,
                            )?)?,
                        }
                    }
                    Some(SpotScale::Price(spot_price)) => value_at(spot_price)?,
                    None => {
                        spot.unpriced = true;
                        I80F48::ZERO
                    }
                };
            }

            Ok((value, lower_price, premium_price, 0))
        }
        RiskTier::Isolated => Ok((I80F48::ZERO, I80F48::ZERO, I80F48::ZERO, 0)),
    }
}

/// Calculate weighted liability value (standalone version for heap reuse).
#[inline(always)]
/// With `spot`, also records the value [`SpotTotals`] counts. A rejected spot price counts the
/// debt at this valuation and marks it `liability_unpriced`, leaving the caller to reject.
fn calc_weighted_liab_value_standalone(
    balance: &Balance,
    bank: &Bank,
    price_adapter_result: &MarginfiResult<OraclePriceFeedAdapter>,
    requirement_type: RequirementType,
    liq_cache: &mut Option<&mut LiquidationPriceCache>,
    position_index: usize,
    spot: Option<&mut SpotLeg>,
) -> MarginfiResult<(I80F48, I80F48)> {
    // Propagate the original oracle error (e.g., PythPushStalePrice, SwitchboardStalePrice)
    let price_feed = match price_adapter_result {
        Ok(adapter) => adapter,
        Err(e) => {
            // Extract error code and re-create the error to propagate it
            let err_code = match e {
                anchor_lang::error::Error::AnchorError(inner) => inner.as_ref().error_code_number,
                anchor_lang::error::Error::ProgramError(inner) => {
                    match inner.as_ref().program_error {
                        ProgramError::Custom(code) => code,
                        _ => MarginfiError::InvalidOracleSetup as u32,
                    }
                }
            };
            return Err(error!(MarginfiError::from(err_code)));
        }
    };

    let liability_weight = bank
        .config
        .get_weight(requirement_type, BalanceSide::Liabilities);

    let higher_price = if let Some(cache) = liq_cache.as_mut() {
        let price_with_confidence = price_feed.get_price_and_confidence_of_type(
            requirement_type.get_oracle_price_type(),
            bank.config.oracle_max_confidence,
        )?;
        cache.record(requirement_type, position_index, price_with_confidence);
        apply_price_bias(price_with_confidence, PriceBias::High)?
    } else {
        price_feed.get_price_of_type(
            requirement_type.get_oracle_price_type(),
            Some(PriceBias::High),
            bank.config.oracle_max_confidence,
        )?
    };

    let amount = bank.get_liability_amount(balance.liability_shares.into())?;
    let decimals = bank.get_balance_decimals();
    let value = calc_value(amount, higher_price, decimals, Some(liability_weight))?;

    if let Some(spot) = spot {
        let max_confidence = bank.config.oracle_max_confidence;
        // Spot and EMA carry separate confidences: the EMA read above can pass while this fails.
        // Failing here would fail callers that never act on the spot totals (pulse, a tagged
        // liquidator), so the debt keeps its EMA value and the flag makes the totals unusable.
        let scale = spot_scale(price_feed, PriceBias::High, max_confidence).unwrap_or_else(|| {
            spot.liability_unpriced = true;
            SpotScale::Same
        });
        let value_at = |price: I80F48| calc_value(amount, price, decimals, Some(liability_weight));
        (spot.liability_value, spot.liability_scale) = match scale {
            SpotScale::Same => (value, scale),
            SpotScale::Ratio(spot_price, ema_price) => {
                match scale_to_spot(value, spot_price, ema_price) {
                    Some(spot_value) => (spot_value, scale),
                    None => {
                        let spot_price =
                            read_spot_price(price_feed, PriceBias::High, max_confidence)?;
                        (value_at(spot_price)?, SpotScale::Price(spot_price))
                    }
                }
            }
            SpotScale::Price(spot_price) => (value_at(spot_price)?, scale),
        };
    }

    Ok((value, higher_price))
}

pub trait LendingAccountImpl {
    fn get_first_empty_balance(&self) -> Option<usize>;
    fn sort_balances(&mut self);
    fn reserve_n_tags(&mut self, n: usize) -> [u16; ORDER_ACTIVE_TAGS];
    fn get_balance_index(&self, bank_pk: &Pubkey) -> MarginfiResult<usize>;
    fn has_liabilities(&self) -> bool;
}

impl LendingAccountImpl for LendingAccount {
    fn get_first_empty_balance(&self) -> Option<usize> {
        self.balances.iter().position(|b| !b.is_active())
    }

    /// True if any active balance carries a liability. A withdraw from an account with no
    /// liabilities is risk-free and stays allowed during a circuit-breaker halt.
    fn has_liabilities(&self) -> bool {
        self.balances
            .iter()
            .any(|b| b.is_active() && !b.is_empty(BalanceSide::Liabilities))
    }

    fn sort_balances(&mut self) {
        // Sort all balances in descending order by bank_pk
        self.balances
            .sort_by_key(|balance| core::cmp::Reverse(balance.bank_pk));
    }

    /// Finds n free tags for new orders, starting with newer ones first
    /// n is expected to be <= [`ORDER_ACTIVE_TAGS`].
    /// It fills only the first n, leaving the rest as 0.
    fn reserve_n_tags(&mut self, n: usize) -> [u16; ORDER_ACTIVE_TAGS] {
        assert!(n <= ORDER_ACTIVE_TAGS, "Invalid tag count");

        let used: BTreeSet<u16> = self
            .balances
            .iter()
            .filter(|b| b.is_active() && b.tag != 0)
            .map(|b| b.tag)
            .collect();

        let mut tags = [0u16; ORDER_ACTIVE_TAGS];

        let mut next = self.last_tag_used.wrapping_add(1);

        let mut filled = 0;

        while filled < n {
            if next == 0 {
                next = 1;
            }

            if !used.contains(&next) {
                tags[filled] = next;
                filled += 1;
            }

            next = next.wrapping_add(1);
        }

        if n > 0 {
            self.last_tag_used = tags[n - 1];
        }

        tags
    }

    fn get_balance_index(&self, bank_pk: &Pubkey) -> MarginfiResult<usize> {
        let index = self
            .balances
            .binary_search_by(|balance| bank_pk.cmp(&balance.bank_pk))
            .ok()
            .and_then(|index| self.balances[index].is_active().then_some(index))
            .ok_or(MarginfiError::LendingAccountBalanceNotFound)?;

        Ok(index)
    }
}

pub trait BalanceImpl {
    fn change_asset_shares(&mut self, delta: I80F48) -> MarginfiResult;
    fn change_liability_shares(&mut self, delta: I80F48) -> MarginfiResult;
    fn close(&mut self) -> MarginfiResult;
}

impl BalanceImpl for Balance {
    fn change_asset_shares(&mut self, delta: I80F48) -> MarginfiResult {
        let asset_shares: I80F48 = self.asset_shares.into();
        self.asset_shares = asset_shares
            .checked_add(delta)
            .ok_or_else(math_error!())?
            .into();
        Ok(())
    }

    fn change_liability_shares(&mut self, delta: I80F48) -> MarginfiResult {
        let liability_shares: I80F48 = self.liability_shares.into();
        self.liability_shares = liability_shares
            .checked_add(delta)
            .ok_or_else(math_error!())?
            .into();
        Ok(())
    }

    fn close(&mut self) -> MarginfiResult {
        *self = Self::empty_deactivated();

        Ok(())
    }
}

fn clear_stale_order_tag(balance: &mut Balance, side_before: Option<BalanceSide>) {
    let side_after = balance.get_side();
    if side_after.is_none() || side_after != side_before {
        balance.tag = 0;
    }
}

pub struct BankAccountWrapper<'a> {
    pub balance: &'a mut Balance,
    pub bank: &'a mut Bank,
}

/// Snapshot a bank's position costs. Integration and staked classifications take precedence
/// over the oracle classification.
pub fn position_cost_flags(bank: &Bank) -> u8 {
    let mut flags = BALANCE_COST_INITIALIZED;
    if is_integration_asset_tag(bank.config.asset_tag) || bank.config.asset_tag == ASSET_TAG_STAKED
    {
        flags |= BALANCE_VERY_COSTLY;
    } else {
        // Exhaustive on purpose: a new oracle setup must pick its cost tier here.
        flags |= match bank.config.oracle_setup {
            OracleSetup::None
            | OracleSetup::PythLegacy
            | OracleSetup::SwitchboardV2
            | OracleSetup::PythPushOracle
            | OracleSetup::SwitchboardPull
            | OracleSetup::Fixed
            | OracleSetup::Scope => 0,
            OracleSetup::PythMSOL
            | OracleSetup::PythLST
            | OracleSetup::PTPyth
            | OracleSetup::PTFixed => BALANCE_SOMEWHAT_COSTLY,
            // Integration and staked oracles, normally classified by the asset tag above
            OracleSetup::StakedWithPythPush
            | OracleSetup::KaminoPythPush
            | OracleSetup::KaminoSwitchboardPull
            | OracleSetup::DriftPythPull
            | OracleSetup::DriftSwitchboardPull
            | OracleSetup::SolendPythPull
            | OracleSetup::SolendSwitchboardPull
            | OracleSetup::FixedKamino
            | OracleSetup::FixedDrift
            | OracleSetup::JuplendPythPull
            | OracleSetup::JuplendSwitchboardPull
            | OracleSetup::FixedJuplend
            | OracleSetup::KaminoMSOL
            | OracleSetup::JuplendMSOL
            | OracleSetup::KaminoLST
            | OracleSetup::JuplendLST
            | OracleSetup::ScopeKamino
            | OracleSetup::ScopeJuplend => BALANCE_VERY_COSTLY,
        };
    }
    if bank.get_flag(CIRCUIT_BREAKER_ENABLED) {
        flags |= BALANCE_CIRCUIT_BREAKER;
    }
    flags
}

/// Uninitialized legacy balances count at the base cost until backfilled.
pub fn position_cost(flags: u8) -> u32 {
    let cost = if flags & BALANCE_VERY_COSTLY != 0 {
        POSITION_VERY_COSTLY
    } else if flags & BALANCE_SOMEWHAT_COSTLY != 0 {
        POSITION_SOMEWHAT_COSTLY
    } else {
        POSITION_BASE_COST
    };
    let breaker = if flags & BALANCE_CIRCUIT_BREAKER != 0 {
        POSITION_CIRCUIT_BREAKER_SURCHARGE
    } else {
        0
    };
    cost + breaker
}

pub fn check_position_cost_budget(lending_account: &LendingAccount, bank: &Bank) -> MarginfiResult {
    let current_cost: u32 = lending_account
        .balances
        .iter()
        .filter(|balance| balance.is_active())
        .map(|balance| position_cost(balance.flags))
        .sum();
    check!(
        current_cost + position_cost(position_cost_flags(bank)) <= POSITION_COST_BUDGET,
        MarginfiError::PositionCostBudgetExceeded
    );
    Ok(())
}

/// Refresh only cost flags, preserving unrelated flags such as receivership eligibility.
pub fn refresh_balance_cost_flags(balance: &mut Balance, bank: &Bank) {
    balance.flags = (balance.flags & !BALANCE_COST_FLAGS) | position_cost_flags(bank);
}

impl<'a> BankAccountWrapper<'a> {
    // Find existing user lending account balance by bank address.
    pub fn find(
        bank_pk: &Pubkey,
        bank: &'a mut Bank,
        lending_account: &'a mut LendingAccount,
    ) -> MarginfiResult<BankAccountWrapper<'a>> {
        let balance = lending_account
            .balances
            .iter_mut()
            .find(|balance| balance.is_active() && balance.bank_pk.eq(bank_pk))
            .ok_or_else(|| error!(MarginfiError::BankAccountNotFound))?;

        Ok(Self { balance, bank })
    }

    // Find existing user lending account balance by bank address.
    // Create it if not found.
    pub fn find_or_create(
        bank_pk: &Pubkey,
        bank: &'a mut Bank,
        lending_account: &'a mut LendingAccount,
    ) -> MarginfiResult<BankAccountWrapper<'a>> {
        let balance_index = lending_account
            .balances
            .iter()
            .position(|balance| balance.is_active() && balance.bank_pk.eq(bank_pk));

        match balance_index {
            Some(balance_index) => {
                let balance = lending_account
                    .balances
                    .get_mut(balance_index)
                    .ok_or_else(|| error!(MarginfiError::BankAccountNotFound))?;

                Ok(Self { balance, bank })
            }
            None => {
                check_position_cost_budget(lending_account, bank)?;
                // Enforce the costly-position limit before creating a new one. Integration and
                // staked balances both cost 3-5 remaining accounts each against a 64-account
                // transaction, and they never mix on one account, so one shared cap covers both.
                let costly = |tag: u8| is_integration_asset_tag(tag) || tag == ASSET_TAG_STAKED;
                if costly(bank.config.asset_tag) {
                    let costly_position_count = lending_account
                        .balances
                        .iter()
                        .filter(|b| b.is_active() && costly(b.bank_asset_tag))
                        .count();

                    // Note: this check is disabled in local integration tests so that we can measure the performance and
                    // eventually get rid of this limit altogether.
                    if live!() {
                        check!(
                            costly_position_count < MAX_COSTLY_POSITIONS,
                            MarginfiError::CostlyPositionLimitExceeded
                        );
                    }
                }
                let empty_index = lending_account
                    .get_first_empty_balance()
                    .ok_or_else(|| error!(MarginfiError::LendingAccountBalanceSlotsFull))?;

                lending_account.balances[empty_index] = Balance {
                    active: 1,
                    bank_pk: *bank_pk,
                    bank_asset_tag: bank.config.asset_tag,
                    tag: 0,
                    premium_rate_snapshot: 0,
                    asset_shares: I80F48::ZERO.into(),
                    liability_shares: I80F48::ZERO.into(),
                    premium_outstanding: I80F48::ZERO.into(),
                    last_update: Clock::get()?.unix_timestamp as u64,
                    flags: position_cost_flags(bank),
                    _padding: [0; 7],
                };

                Ok(Self {
                    balance: lending_account.balances.get_mut(empty_index).unwrap(),
                    bank,
                })
            }
        }
    }

    /// Materialize pending premium at the current snapshot rate. On premium-inactive banks OR
    /// non-liability balances the receivable is written off instead: health no longer projects
    /// it (or never legitimately could), so repay must not collect it — and a stale value left
    /// on an asset-side balance would turn into live premium debt on an asset→liability flip.
    pub fn claim_premium(&mut self) -> MarginfiResult {
        let has_liabs = I80F48::from(self.balance.liability_shares)
            .is_positive_with_tolerance(ZERO_AMOUNT_THRESHOLD);
        if !self.bank.get_flag(PREMIUM_ACTIVE) || !has_liabs {
            let residual: I80F48 = self.balance.premium_outstanding.into();
            if residual != I80F48::ZERO || self.balance.premium_rate_snapshot != 0 {
                debug!(
                    "premium-inactive bank or non-liability balance: writing off value {}",
                    residual
                );
                self.balance.write_off_premium();
            }
            return Ok(());
        }
        let liability_amount = self
            .bank
            .get_liability_amount(self.balance.liability_shares.into())?;
        self.balance.claim_premium(
            liability_amount,
            self.bank.premium_activated_at,
            Clock::get()?.unix_timestamp as u64,
        )
    }

    /// Move up to `max_amount` of materialized premium into the bank's swept-premium counter.
    /// ONLY call where the same tokens verifiably arrive in the liquidity vault (repay), or the
    /// sweep would take lenders' liquidity. Returns the amount settled.
    pub fn settle_premium(&mut self, max_amount: I80F48) -> MarginfiResult<I80F48> {
        let outstanding: I80F48 = self.balance.premium_outstanding.into();
        let settled = outstanding.min(max_amount).max(I80F48::ZERO);
        if settled > I80F48::ZERO {
            self.balance.premium_outstanding = outstanding
                .checked_sub(settled)
                .ok_or_else(math_error!())?
                .into();
            self.bank.collected_premium_outstanding =
                I80F48::from(self.bank.collected_premium_outstanding)
                    .checked_add(settled)
                    .ok_or_else(math_error!())?
                    .into();
        }
        Ok(settled)
    }

    /// Zero the receivable (and rate snapshot) without crediting the bank (token-less debt
    /// clearing: bankruptcy, tokenless repayment, flips). Returns the amount written off.
    pub fn write_off_premium(&mut self) -> MarginfiResult<I80F48> {
        let outstanding: I80F48 = self.balance.premium_outstanding.into();
        if outstanding > I80F48::ZERO {
            debug!("writing off premium receivable: {}", outstanding);
        }
        self.balance.write_off_premium();
        Ok(outstanding)
    }

    // ------------ Borrow / Lend primitives

    /// Deposit an asset, will error if this repays a liability instead of increasing a asset.
    /// Returns the asset share delta minted.
    pub fn deposit(&mut self, amount: I80F48) -> MarginfiResult<I80F48> {
        self.increase_balance_internal(amount, BalanceIncreaseType::DepositOnly)
    }

    /// Deposit an asset, ignoring repayment of liabilities. Useful only for banks where borrowing is disabled.
    /// Returns the asset share delta minted.
    pub fn deposit_no_repay(&mut self, amount: I80F48) -> MarginfiResult<I80F48> {
        self.increase_balance_internal(amount, BalanceIncreaseType::DepositOnly)
    }

    /// Repay a liability, will error if there is not enough liability - depositing is not allowed.
    /// Returns the liability share delta burned.
    pub fn repay(&mut self, amount: I80F48) -> MarginfiResult<I80F48> {
        self.increase_balance_internal(amount, BalanceIncreaseType::RepayOnly)
    }

    /// Withdraw an asset, will error if there is not enough asset - borrowing is not allowed.
    /// Returns the asset share delta burned.
    pub fn withdraw(&mut self, amount: I80F48) -> MarginfiResult<I80F48> {
        self.decrease_balance_internal(amount, BalanceDecreaseType::WithdrawOnly)
    }

    /// Incur a borrow, will error if this withdraws an asset instead of increasing a liability.
    /// Returns the liability share delta minted.
    pub fn borrow(&mut self, amount: I80F48) -> MarginfiResult<I80F48> {
        self.decrease_balance_internal(amount, BalanceDecreaseType::BorrowOnly)
    }

    /// Deposit an asset, ignoring deposit caps, will error if this repays a liability instead of increasing a asset.
    /// Returns the asset share delta minted. Note: in the bypass/flip case (liability -> asset) only the
    /// asset side is reported, not any liability shares burned, so don't use this return value for events.
    pub fn deposit_ignore_deposit_cap(&mut self, amount: I80F48) -> MarginfiResult<I80F48> {
        self.increase_balance_internal(amount, BalanceIncreaseType::BypassDepositLimit)
    }

    /// Incur a borrow, ignoring borrow caps, will error if this withdraws an asset instead of increasing a liability.
    /// Returns the liability share delta minted. Note: in the bypass/flip case (asset -> liability) only the
    /// liability side is reported, not any asset shares burned, so don't use this return value for events.
    pub fn withdraw_ignore_borrow_cap(&mut self, amount: I80F48) -> MarginfiResult<I80F48> {
        self.decrease_balance_internal(amount, BalanceDecreaseType::BypassBorrowLimit)
    }

    /// Withdraw existing asset in full - will error if there is no asset.
    /// When `in_receivership` is true, clears the bank's liquidation price cache lock
    /// so that banks whose balances are closed mid-liquidation don't stay permanently locked.
    /// Returns `(spl_withdraw_amount, asset_share_delta)`.
    pub fn withdraw_all(&mut self, in_receivership: bool) -> MarginfiResult<(u64, I80F48)> {
        let total_asset_shares: I80F48;
        let current_asset_amount: I80F48;
        let current_liability_amount: I80F48;
        {
            let balance = &mut self.balance;
            let bank = &mut self.bank;

            total_asset_shares = balance.asset_shares.into();
            current_asset_amount = bank.get_asset_amount(total_asset_shares)?;
            current_liability_amount =
                bank.get_liability_amount(balance.liability_shares.into())?;
        }

        debug!("Withdrawing all: {}", current_asset_amount);

        check!(
            current_asset_amount.is_positive_with_tolerance(ZERO_AMOUNT_THRESHOLD),
            MarginfiError::NoAssetFound
        );

        // Note: a deposit can, in edge cases, have liability dust below the ZERO threshold. This
        // dust becomes "bad debt"
        check!(
            current_liability_amount.is_zero_with_tolerance(ZERO_AMOUNT_THRESHOLD),
            MarginfiError::NoAssetFound
        );

        let spl_withdraw_amount = current_asset_amount
            .checked_floor()
            .ok_or_else(math_error!())?;
        let insurance_fee_amount = current_asset_amount
            .checked_sub(spl_withdraw_amount)
            .ok_or_else(math_error!())?;

        self.close_balance_internal(in_receivership, insurance_fee_amount)?;
        self.bank.check_utilization_ratio()?;

        let spl_withdraw_amount = spl_withdraw_amount
            .checked_to_num()
            .ok_or_else(math_error!())?;

        Ok((spl_withdraw_amount, total_asset_shares))
    }

    /// Repay existing liability in full - will error if there is no liability.
    /// When `in_receivership` is true, clears the bank's liquidation price cache lock
    /// so that banks whose balances are closed mid-liquidation don't stay permanently locked.
    /// `settle_premium` adds the materialized premium to the amount owed; pass false ONLY for
    /// tokenless repayments (the receivable is written off instead).
    /// Returns `(spl_repay_amount, liability_share_delta)`.
    pub fn repay_all(
        &mut self,
        in_receivership: bool,
        settle_premium: bool,
    ) -> MarginfiResult<(u64, I80F48)> {
        // Materialize pending premium before computing the total owed.
        self.claim_premium()?;

        let total_liability_shares: I80F48;
        let current_liability_amount: I80F48;
        let current_asset_amount: I80F48;
        {
            let balance = &mut self.balance;
            let bank = &mut self.bank;

            total_liability_shares = balance.liability_shares.into();
            current_liability_amount = bank.get_liability_amount(total_liability_shares)?;
            current_asset_amount = bank.get_asset_amount(balance.asset_shares.into())?;
        }

        debug!("Repaying all: {}", current_liability_amount,);

        check!(
            current_liability_amount.is_positive_with_tolerance(ZERO_AMOUNT_THRESHOLD),
            MarginfiError::NoLiabilityFound
        );

        // Note: a debt can, in edge cases, have asset dust below the ZERO threshold. This dust is
        // credited to insurance.
        check!(
            current_asset_amount.is_zero_with_tolerance(ZERO_AMOUNT_THRESHOLD),
            MarginfiError::NoLiabilityFound
        );

        let premium_outstanding: I80F48 = self.balance.premium_outstanding.into();
        let total_owed = if settle_premium && premium_outstanding > I80F48::ZERO {
            // The premium tokens arrive in the liquidity vault with this repayment; book them
            // as collected (pending sweep to the protocol premium wallet).
            self.bank.collected_premium_outstanding =
                I80F48::from(self.bank.collected_premium_outstanding)
                    .checked_add(premium_outstanding)
                    .ok_or_else(math_error!())?
                    .into();
            current_liability_amount
                .checked_add(premium_outstanding)
                .ok_or_else(math_error!())?
        } else {
            if premium_outstanding > I80F48::ZERO {
                debug!(
                    "tokenless repay_all: writing off premium receivable {}",
                    premium_outstanding
                );
            }
            current_liability_amount
        };

        let spl_deposit_amount = total_owed.checked_ceil().ok_or_else(math_error!())?;
        let insurance_fee_amount = spl_deposit_amount
            .checked_sub(total_owed)
            .ok_or_else(math_error!())?
            .checked_add(current_asset_amount)
            .ok_or_else(math_error!())?;

        // Note: `close_balance_internal` zeroes `premium_outstanding` via `Balance::close`
        // (settled or written off above).
        self.close_balance_internal(in_receivership, insurance_fee_amount)?;

        let spl_repay_amount = spl_deposit_amount
            .checked_to_num()
            .ok_or_else(math_error!())?;

        Ok((spl_repay_amount, total_liability_shares))
    }

    /// When `in_receivership` is true, clears the bank's liquidation price cache lock
    /// so that banks whose balances are closed mid-liquidation don't stay permanently locked.
    pub fn close_balance(&mut self, in_receivership: bool) -> MarginfiResult<()> {
        let current_liability_amount: I80F48;
        let current_asset_amount: I80F48;
        {
            let balance = &mut self.balance;
            let bank = &mut self.bank;

            current_liability_amount =
                bank.get_liability_amount(balance.liability_shares.into())?;
            current_asset_amount = bank.get_asset_amount(balance.asset_shares.into())?;
        }

        check!(
            current_liability_amount.is_zero_with_tolerance(ZERO_AMOUNT_THRESHOLD),
            MarginfiError::IllegalBalanceState,
            "Balance has existing debt"
        );

        check!(
            current_asset_amount.is_zero_with_tolerance(ZERO_AMOUNT_THRESHOLD),
            MarginfiError::IllegalBalanceState,
            "Balance has existing assets"
        );

        self.close_balance_internal(in_receivership, current_asset_amount)?;

        Ok(())
    }

    /// Finalizes a close (AFTER the caller has validated that the balance is closeable for its
    /// instruction-specific semantics).
    ///
    /// Closing tolerates dust on the opposite side:
    /// * A liability might still have dust asset shares. Pass what is leftover in
    ///   `insurance_fee_amount` so the shares are not orphaned but rather added to insurance.
    /// * Assets that still have a dust-liability will transform those dust shares into bad debt.
    pub(crate) fn close_balance_internal(
        &mut self,
        in_receivership: bool,
        insurance_fee_amount: I80F48,
    ) -> MarginfiResult {
        let balance = &mut self.balance;
        let bank = &mut self.bank;

        let asset_shares: I80F48 = balance.asset_shares.into();
        let liability_shares: I80F48 = balance.liability_shares.into();
        // Counters are incremented in `*_balance_internal` when shares cross
        // `ZERO_AMOUNT_THRESHOLD` upward; match that condition so we don't
        // double-decrement positions that already crossed downward earlier.
        let had_assets = asset_shares.is_positive_with_tolerance(ZERO_AMOUNT_THRESHOLD);
        let had_liabs = liability_shares.is_positive_with_tolerance(ZERO_AMOUNT_THRESHOLD);

        balance.close()?;

        if in_receivership {
            bank.cache.clear_liquidation_price_cache_locked();
        }

        if insurance_fee_amount > I80F48::ZERO {
            bank.collected_insurance_fees_outstanding =
                I80F48::from(bank.collected_insurance_fees_outstanding)
                    .checked_add(insurance_fee_amount)
                    .ok_or_else(math_error!())?
                    .into();
        }

        // Note: deposit limits only apply to positive share changes, so it doesn't matter here.
        bank.change_asset_shares(-asset_shares, false)?;
        // Liability-side dust = bad debt the borrower never repaid. Decrementing
        // here makes the loss explicit instead of leaving phantom shares in
        // `total_liability_shares` that would compound interest indefinitely.
        bank.change_liability_shares(-liability_shares, true)?;

        if had_assets {
            bank.decrement_lending_position_count();
        }
        if had_liabs {
            bank.decrement_borrowing_position_count();
        }

        Ok(())
    }

    // ------------ Internal accounting logic

    /// Note: in `BypassDepositLimit` mode, can flip a liability into an asset, a behavior that is used in liquidations.
    fn increase_balance_internal(
        &mut self,
        balance_delta: I80F48,
        operation_type: BalanceIncreaseType,
    ) -> MarginfiResult<I80F48> {
        debug!(
            "Balance increase: {} (type: {:?})",
            balance_delta, operation_type
        );

        let balance = &mut self.balance;
        let bank = &mut self.bank;
        let side_before = balance.get_side();
        // Record if the balance was an asset/liability beforehand
        let had_assets =
            I80F48::from(balance.asset_shares).is_positive_with_tolerance(ZERO_AMOUNT_THRESHOLD);
        let had_liabs = I80F48::from(balance.liability_shares)
            .is_positive_with_tolerance(ZERO_AMOUNT_THRESHOLD);

        let current_liability_shares: I80F48 = balance.liability_shares.into();
        let current_liability_amount = bank.get_liability_amount(current_liability_shares)?;

        // Claim premium at the pre-mutation debt; otherwise write off any residual. Must stay
        // pre-mutation: the clear must run BEFORE a flip creates the liability side, or a
        // stale value resurrects as live premium debt.
        if bank.get_flag(PREMIUM_ACTIVE) && had_liabs {
            balance.claim_premium(
                current_liability_amount,
                bank.premium_activated_at,
                Clock::get()?.unix_timestamp as u64,
            )?;
        } else if I80F48::from(balance.premium_outstanding) != I80F48::ZERO
            || balance.premium_rate_snapshot != 0
        {
            balance.write_off_premium();
        }

        let (mut liability_amount_decrease, mut asset_amount_increase) = (
            min(current_liability_amount, balance_delta),
            max(
                balance_delta
                    .checked_sub(current_liability_amount)
                    .ok_or_else(math_error!())?,
                I80F48::ZERO,
            ),
        );

        match operation_type {
            BalanceIncreaseType::RepayOnly => {
                check!(
                    asset_amount_increase.is_zero_with_tolerance(ZERO_AMOUNT_THRESHOLD),
                    MarginfiError::OperationRepayOnly
                );
                // Clamp tolerated dust to zero so it isn't booked as a new asset position.
                asset_amount_increase = I80F48::ZERO;
            }
            BalanceIncreaseType::DepositOnly => {
                check!(
                    liability_amount_decrease.is_zero_with_tolerance(ZERO_AMOUNT_THRESHOLD),
                    MarginfiError::OperationDepositOnly
                );
                // Clamp tolerated dust to zero so it isn't consumed from an unrelated liability.
                liability_amount_decrease = I80F48::ZERO;
            }
            _ => {}
        }

        // Skip the no-op share updates when a side has no movement (e.g. a pure deposit has no
        // liability to repay, a pure repay adds no assets). The amounts are `max(_, 0)`, so `> 0`
        // captures exactly the cases where `change_*_shares(0)` would have been a no-op.
        let asset_shares_increase = if asset_amount_increase > I80F48::ZERO {
            let shares = bank.get_asset_shares(asset_amount_increase)?;
            balance.change_asset_shares(shares)?;
            bank.change_asset_shares(
                shares,
                matches!(operation_type, BalanceIncreaseType::BypassDepositLimit),
            )?;
            shares
        } else {
            I80F48::ZERO
        };

        let liability_shares_decrease = if liability_amount_decrease > I80F48::ZERO {
            let shares = bank.get_liability_shares(liability_amount_decrease)?;
            balance.change_liability_shares(-shares)?;
            bank.change_liability_shares(-shares, true)?;
            shares
        } else {
            I80F48::ZERO
        };

        // Record if the balance was an asset/liability after
        let has_assets =
            I80F48::from(balance.asset_shares).is_positive_with_tolerance(ZERO_AMOUNT_THRESHOLD);
        let has_liabs = I80F48::from(balance.liability_shares)
            .is_positive_with_tolerance(ZERO_AMOUNT_THRESHOLD);
        // Increment position counts depending on the before/after state of the balance
        if !had_assets && has_assets {
            bank.increment_lending_position_count();
        }
        if had_assets && !has_assets {
            bank.decrement_lending_position_count();
        }
        if !had_liabs && has_liabs {
            bank.increment_borrowing_position_count();
        }
        if had_liabs && !has_liabs {
            bank.decrement_borrowing_position_count();
        }
        // Below EMPTY_BALANCE_THRESHOLD health treats the liability as empty, so clear the
        // premium too — otherwise a book-transfer that leaves dust (liquidation) strands a
        // receivable that health never projects.
        // INVARIANT: every liquidation path that can close a liability settles premium BEFORE
        // this fires. The liquidatee's liab_bank leg cannot close (`ExhaustedLiability` uses
        // the SAME `Balance::is_empty` predicate); the LIQUIDATOR's asset_bank leg — the one
        // reachable full close — settles via `settle_premium` in `lending_account_liquidate`
        // before the credit lands here; receivership's `repay_all` settles likewise. So this
        // write-off only ever clears a receivable that was already settled or legitimately
        // forgiven (bankruptcy / tokenless repayment / asset-side flips).
        if had_liabs && balance.is_empty(BalanceSide::Liabilities) {
            balance.write_off_premium();
        }

        clear_stale_order_tag(balance, side_before);

        let share_amount = match operation_type {
            BalanceIncreaseType::RepayOnly => liability_shares_decrease,
            BalanceIncreaseType::Any
            | BalanceIncreaseType::DepositOnly
            | BalanceIncreaseType::BypassDepositLimit => asset_shares_increase,
        };

        Ok(share_amount)
    }

    /// Note: in `BypassBorrowLimit` mode, can flip a deposit into a liability, a behavior that is used in liquidations.
    /// It will also ignore the utilization ratio check in this case, so that the liquidation can continue even if
    /// if the bank is so bankrupt that assets < liabs.
    fn decrease_balance_internal(
        &mut self,
        balance_delta: I80F48,
        operation_type: BalanceDecreaseType,
    ) -> MarginfiResult<I80F48> {
        debug!(
            "Balance decrease: {} of (type: {:?})",
            balance_delta, operation_type
        );

        let balance = &mut self.balance;
        let bank = &mut self.bank;
        let side_before = balance.get_side();
        let had_assets =
            I80F48::from(balance.asset_shares).is_positive_with_tolerance(ZERO_AMOUNT_THRESHOLD);
        let had_liabs = I80F48::from(balance.liability_shares)
            .is_positive_with_tolerance(ZERO_AMOUNT_THRESHOLD);

        // Claim premium at the pre-mutation debt; otherwise write off any residual. Must stay
        // pre-mutation: liquidation's `BypassBorrowLimit` withdraw can flip an asset into a
        // liability here, and the clear must run BEFORE the flip.
        if bank.get_flag(PREMIUM_ACTIVE) && had_liabs {
            let current_liability_amount =
                bank.get_liability_amount(balance.liability_shares.into())?;
            balance.claim_premium(
                current_liability_amount,
                bank.premium_activated_at,
                Clock::get()?.unix_timestamp as u64,
            )?;
        } else if I80F48::from(balance.premium_outstanding) != I80F48::ZERO
            || balance.premium_rate_snapshot != 0
        {
            balance.write_off_premium();
        }

        let current_asset_shares: I80F48 = balance.asset_shares.into();
        let current_asset_amount = bank.get_asset_amount(current_asset_shares)?;

        let (mut asset_amount_decrease, mut liability_amount_increase) = (
            min(current_asset_amount, balance_delta),
            max(
                balance_delta
                    .checked_sub(current_asset_amount)
                    .ok_or_else(math_error!())?,
                I80F48::ZERO,
            ),
        );

        match operation_type {
            BalanceDecreaseType::WithdrawOnly => {
                check!(
                    liability_amount_increase.is_zero_with_tolerance(ZERO_AMOUNT_THRESHOLD),
                    MarginfiError::OperationWithdrawOnly
                );
                // Clamp tolerated dust to zero so it isn't booked as a new liability position.
                liability_amount_increase = I80F48::ZERO;
            }
            BalanceDecreaseType::BorrowOnly => {
                check!(
                    asset_amount_decrease.is_zero_with_tolerance(ZERO_AMOUNT_THRESHOLD),
                    MarginfiError::OperationBorrowOnly
                );
                // Clamp tolerated dust to zero so it isn't consumed from an unrelated asset.
                asset_amount_decrease = I80F48::ZERO;
            }
            _ => {}
        }

        // Skip the no-op share updates when a side has no movement (e.g. a pure withdraw adds no
        // liability, a pure borrow removes no assets). The amounts are `max(_, 0)`, so `> 0`
        // captures exactly the cases where `change_*_shares(0)` would have been a no-op.
        let asset_shares_decrease = if asset_amount_decrease > I80F48::ZERO {
            let shares = bank.get_asset_shares(asset_amount_decrease)?;
            // If asset share value > 2^48, this prevents a 1-satoshi withdraw from trunctuating.
            check!(
                shares > I80F48::ZERO,
                MarginfiError::IllegalBalanceState,
                "Withdraw would transfer assets without burning shares"
            );
            balance.change_asset_shares(-shares)?;
            bank.change_asset_shares(-shares, false)?;
            shares
        } else {
            I80F48::ZERO
        };

        let liability_shares_increase = if liability_amount_increase > I80F48::ZERO {
            let shares = bank.get_liability_shares(liability_amount_increase)?;
            balance.change_liability_shares(shares)?;
            bank.change_liability_shares(
                shares,
                matches!(operation_type, BalanceDecreaseType::BypassBorrowLimit),
            )?;
            shares
        } else {
            I80F48::ZERO
        };

        // Only liquidation is allowed to bypass this check.
        if !matches!(operation_type, BalanceDecreaseType::BypassBorrowLimit) {
            bank.check_utilization_ratio()?;
        }

        let has_assets =
            I80F48::from(balance.asset_shares).is_positive_with_tolerance(ZERO_AMOUNT_THRESHOLD);
        let has_liabs = I80F48::from(balance.liability_shares)
            .is_positive_with_tolerance(ZERO_AMOUNT_THRESHOLD);

        if !had_assets && has_assets {
            bank.increment_lending_position_count();
        }
        if had_assets && !has_assets {
            bank.decrement_lending_position_count();
        }
        if !had_liabs && has_liabs {
            bank.increment_borrowing_position_count();
        }
        if had_liabs && !has_liabs {
            bank.decrement_borrowing_position_count();
        }

        clear_stale_order_tag(balance, side_before);

        let share_amount = match operation_type {
            BalanceDecreaseType::BorrowOnly | BalanceDecreaseType::BypassBorrowLimit => {
                liability_shares_increase
            }
            BalanceDecreaseType::WithdrawOnly => asset_shares_decrease,
        };

        Ok(share_amount)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use bytemuck::Zeroable;
    use fixed_macro::types::I80F48;
    use marginfi_type_crate::types::{
        basis_to_u32, ReconciledEmodeEntry, ACCOUNT_IN_DELEVERAGE, ENGINE_OK, ORACLE_OK,
    };

    #[test]
    fn finalize_health_cache_sets_engine_and_oracle_ok_and_keeps_other_flags() {
        let mut cache = HealthCache::zeroed();
        cache.set_emode_boosted(true);
        cache.set_computed(RequirementType::Maintenance);
        let flags_before = cache.flags;

        finalize_health_cache(&mut cache, 123).unwrap();

        assert_eq!(cache.timestamp, 123);
        assert_eq!(cache.program_version, PROGRAM_VERSION);
        assert_eq!(cache.flags, flags_before | ENGINE_OK | ORACLE_OK);
    }

    #[test]
    fn finalize_health_cache_clears_oracle_ok_after_an_ignored_oracle_error() {
        let mut cache = HealthCache::zeroed();
        cache.set_computed(RequirementType::Initial);
        cache.set_oracle_ok(true);
        // Any nonzero code: a stale asset oracle the pass valued at zero.
        cache.internal_err = 6007;

        finalize_health_cache(&mut cache, 123).unwrap();

        assert!(cache.is_engine_ok());
        assert!(!cache.is_oracle_ok());
    }

    #[test]
    fn finalize_health_cache_rejects_a_cache_with_nothing_computed() {
        let mut cache = HealthCache::zeroed();

        assert!(finalize_health_cache(&mut cache, 123).is_err());
        assert!(!cache.is_engine_ok());
        assert_eq!(cache.timestamp, 0);
    }

    fn computed_cache() -> HealthCache {
        let mut cache = HealthCache::zeroed();
        cache.set_computed(RequirementType::Initial);
        cache
    }

    #[test]
    fn commit_health_cache_finalizes_writes_and_clears_receivership_origin() {
        let mut account = MarginfiAccount::zeroed();
        let mut cache = computed_cache();
        cache.set_receivership_origin(ReceivershipCacheOrigin::Liquidation);

        commit_health_cache(&mut account, cache, 123).unwrap();

        let written = account.health_cache;
        assert_eq!(written.timestamp, 123);
        assert_eq!(written.program_version, PROGRAM_VERSION);
        assert!(written.is_engine_ok());
        assert!(written.is_computed(RequirementType::Initial));
        assert!(!written.has_receivership_origin(ReceivershipCacheOrigin::Liquidation));
    }

    #[test]
    fn commit_health_cache_skips_the_write_in_a_flashloan() {
        let mut account = MarginfiAccount::zeroed();
        account.account_flags |= ACCOUNT_IN_FLASHLOAN;

        // Even a cache with nothing computed is fine here: nothing is finalized or written.
        commit_health_cache(&mut account, HealthCache::zeroed(), 123).unwrap();
        commit_health_cache(&mut account, computed_cache(), 123).unwrap();

        assert_eq!(account.health_cache, HealthCache::zeroed());
    }

    #[test]
    fn commit_health_cache_rejects_a_write_during_receivership() {
        let mut account = MarginfiAccount::zeroed();
        let mut start_cache = computed_cache();
        start_cache.timestamp = 7;
        account
            .set_receivership_start_health_cache(start_cache, ReceivershipCacheOrigin::Deleverage);
        account.account_flags |= ACCOUNT_IN_RECEIVERSHIP;

        assert!(commit_health_cache(&mut account, computed_cache(), 123).is_err());

        // The start-of-receivership cache, and its provenance, survive.
        assert_eq!(account.health_cache.timestamp, 7);
        assert!(account
            .health_cache
            .has_receivership_origin(ReceivershipCacheOrigin::Deleverage));
    }

    #[test]
    fn commit_health_cache_rejects_a_cache_with_nothing_computed() {
        let mut account = MarginfiAccount::zeroed();

        assert!(commit_health_cache(&mut account, HealthCache::zeroed(), 123).is_err());
        assert_eq!(account.health_cache, HealthCache::zeroed());
    }

    #[test]
    fn position_cost_classifies_bank_and_refreshes_only_cost_flags() {
        let mut bank = Bank::zeroed();
        assert_eq!(position_cost(position_cost_flags(&bank)), 60_000);
        for setup in [
            OracleSetup::PythLST,
            OracleSetup::PTPyth,
            OracleSetup::PTFixed,
            OracleSetup::PythMSOL,
        ] {
            bank.config.oracle_setup = setup;
            assert_eq!(position_cost(position_cost_flags(&bank)), 120_000);
        }
        for tag in [
            ASSET_TAG_KAMINO,
            ASSET_TAG_DRIFT,
            ASSET_TAG_SOLEND,
            ASSET_TAG_JUPLEND,
            ASSET_TAG_STAKED,
        ] {
            bank.config.asset_tag = tag;
            // The integration tier takes precedence over the oracle tier.
            assert_eq!(position_cost(position_cost_flags(&bank)), 180_000);
        }
        assert_eq!(
            position_cost(BALANCE_SOMEWHAT_COSTLY | BALANCE_VERY_COSTLY),
            180_000
        );
        bank.update_flag(true, CIRCUIT_BREAKER_ENABLED);
        let mut balance = Balance::empty_deactivated();
        balance.set_receivership_collateral(true);
        refresh_balance_cost_flags(&mut balance, &bank);
        assert_eq!(position_cost(balance.flags), 200_000);
        assert!(balance.is_receivership_collateral());
        assert_ne!(balance.flags & BALANCE_COST_INITIALIZED, 0);

        bank.config.asset_tag = ASSET_TAG_DEFAULT;
        bank.config.oracle_setup = OracleSetup::Fixed;
        bank.update_flag(false, CIRCUIT_BREAKER_ENABLED);
        refresh_balance_cost_flags(&mut balance, &bank);
        assert_eq!(position_cost(balance.flags), 60_000);
        assert!(balance.is_receivership_collateral());
        assert_eq!(
            balance.flags
                & (BALANCE_SOMEWHAT_COSTLY | BALANCE_VERY_COSTLY | BALANCE_CIRCUIT_BREAKER),
            0
        );
    }

    #[test]
    fn position_budget_enforces_boundaries_and_grandfathers_existing_balances() {
        let mut account = LendingAccount::zeroed();
        let mut bank = Bank::zeroed();
        for balance in account.balances.iter_mut().take(15) {
            balance.active = 1; // Legacy uninitialized balances count 60k each.
        }
        assert!(check_position_cost_budget(&account, &bank).is_ok());

        bank.config.oracle_setup = OracleSetup::PTPyth;
        for balance in account.balances.iter_mut() {
            *balance = Balance::empty_deactivated();
        }
        for balance in account.balances.iter_mut().take(10) {
            balance.active = 1;
            refresh_balance_cost_flags(balance, &bank);
        }
        assert!(check_position_cost_budget(&account, &bank).is_ok()); // 1.32M
        account.balances[10].active = 1;
        refresh_balance_cost_flags(&mut account.balances[10], &bank);
        assert!(check_position_cost_budget(&account, &bank).is_err()); // 1.44M

        let existing_key = Pubkey::new_unique();
        account.balances[0].bank_pk = existing_key;
        assert!(BankAccountWrapper::find_or_create(&existing_key, &mut bank, &mut account).is_ok());
        assert!(
            BankAccountWrapper::find_or_create(&Pubkey::new_unique(), &mut bank, &mut account)
                .is_err()
        );

        for balance in account.balances.iter_mut() {
            *balance = Balance::empty_deactivated();
        }
        bank.config.asset_tag = ASSET_TAG_KAMINO;
        bank.update_flag(true, CIRCUIT_BREAKER_ENABLED);
        for balance in account.balances.iter_mut().take(6) {
            balance.active = 1;
            refresh_balance_cost_flags(balance, &bank);
        }
        assert!(check_position_cost_budget(&account, &bank).is_ok()); // exactly 1.4M
        account.balances[6].active = 1;
        refresh_balance_cost_flags(&mut account.balances[6], &bank);
        bank.config.asset_tag = ASSET_TAG_DEFAULT;
        bank.config.oracle_setup = OracleSetup::Fixed;
        assert!(check_position_cost_budget(&account, &bank).is_err()); // 1.48M

        for balance in account.balances.iter_mut() {
            *balance = Balance::empty_deactivated();
        }
        for balance in account.balances.iter_mut().take(15) {
            balance.active = 1;
            refresh_balance_cost_flags(balance, &bank);
        }
        assert!(check_position_cost_budget(&account, &bank).is_ok()); // 16 x 80k
    }

    #[test]
    fn receivership_withdraw_uses_current_start_marker_for_the_asset_balance() {
        let mut account = MarginfiAccount::zeroed();
        let bank = Bank::zeroed();
        let key = Pubkey::new_unique();
        let other_key = Pubkey::new_unique();
        let balance = &mut account.lending_account.balances[8];
        balance.set_active(true);
        balance.bank_pk = key;
        balance.asset_shares = I80F48::ONE.into();
        balance.flags = 2;
        balance.set_receivership_collateral(true);

        // A stale marker is ignored without the current receivership-start cache.
        account.set_flag(ACCOUNT_IN_RECEIVERSHIP, false);
        assert!(!receivership_withdraw_allowed(&account, &key, &bank));
        account
            .health_cache
            .set_receivership_origin(ReceivershipCacheOrigin::Liquidation);
        assert!(receivership_withdraw_allowed(&account, &key, &bank));
        assert!(!receivership_withdraw_allowed(&account, &other_key, &bank));
        account
            .health_cache
            .set_receivership_origin(ReceivershipCacheOrigin::Deleverage);
        assert!(receivership_withdraw_allowed(&account, &key, &bank));

        // Sorting preserves the marker with the bank, and cleanup preserves unrelated bits.
        account.lending_account.sort_balances();
        assert!(receivership_withdraw_allowed(&account, &key, &bank));
        let balance = account
            .lending_account
            .balances
            .iter_mut()
            .find(|balance| balance.is_active() && balance.bank_pk == key)
            .unwrap();
        balance.set_receivership_collateral(false);
        assert_eq!(balance.flags, 2);
        assert!(!receivership_withdraw_allowed(&account, &key, &bank));

        let balance = account
            .lending_account
            .balances
            .iter_mut()
            .find(|balance| balance.is_active() && balance.bank_pk == key)
            .unwrap();
        balance.set_receivership_collateral(true);
        balance.close().unwrap();
        assert!(!balance.is_receivership_collateral());
        assert!(!receivership_withdraw_allowed(&account, &key, &bank));
    }

    use anchor_lang::compat::solana_sysvar::program_stubs::{set_syscall_stubs, SyscallStubs};
    use std::cell::Cell;

    thread_local! {
        static TEST_STACK_HEIGHT: Cell<u64> = const { Cell::new(0) };
    }

    struct StackHeightStubs;

    impl SyscallStubs for StackHeightStubs {
        fn sol_get_stack_height(&self) -> u64 {
            TEST_STACK_HEIGHT.with(Cell::get)
        }
    }

    struct RestoreSyscallStubs(Option<Box<dyn SyscallStubs>>);

    impl Drop for RestoreSyscallStubs {
        fn drop(&mut self) {
            set_syscall_stubs(self.0.take().unwrap());
        }
    }

    #[test]
    fn receivership_authorization_limits_stack_height() {
        let _restore = RestoreSyscallStubs(Some(set_syscall_stubs(Box::new(StackHeightStubs))));
        let authority = Pubkey::new_unique();
        let receiver = Pubkey::new_unique();
        let admin = Pubkey::new_unique();
        let mut account = MarginfiAccount::zeroed();
        account.authority = authority;
        account.set_flag(ACCOUNT_IN_RECEIVERSHIP, false);

        // Liquidation and deleverage both use the receivership authorization branch.
        for deleverage in [false, true] {
            if deleverage {
                account.set_flag(ACCOUNT_IN_DELEVERAGE, false);
            }
            for stack_height in 1..=2 {
                TEST_STACK_HEIGHT.with(|height| height.set(stack_height));
                assert!(is_signer_authorized(
                    &account, admin, receiver, true, false, false
                ));
                assert!(!is_signer_authorized(
                    &account, admin, authority, true, false, false
                ));
                assert!(!is_signer_authorized(
                    &account, admin, receiver, false, false, false
                ));
            }

            for stack_height in [3, 4, 5] {
                TEST_STACK_HEIGHT.with(|height| height.set(stack_height));
                assert!(!is_signer_authorized(
                    &account, admin, receiver, true, false, false
                ));
            }
            // Callers that do not opt into receivership retain normal authority checks.
            assert!(is_signer_authorized(
                &account, admin, authority, false, false, false
            ));
        }
    }

    fn same_asset_eligible_bank(mint: Pubkey, oracle_key: Pubkey, liab_weight: I80F48) -> Bank {
        let mut bank = Bank::zeroed();
        bank.mint = mint;
        bank.config.oracle_setup = OracleSetup::PythPushOracle;
        bank.config.oracle_keys[0] = oracle_key;
        bank.config.liability_weight_init = liab_weight.into();
        bank.config.liability_weight_maint = liab_weight.into();
        bank.update_flag(true, BANK_SAME_ASSET_EMODE_ELIGIBLE);
        bank
    }

    const BOOSTED_COLLATERAL_EMODE_TAG: u16 = 42;

    fn emode_config_boosting_tag(weight: I80F48) -> ReconciledEmodeConfig {
        let mut config = ReconciledEmodeConfig {
            count: 1,
            ..Default::default()
        };
        config.entries[0] = ReconciledEmodeEntry {
            collateral_bank_emode_tag: BOOSTED_COLLATERAL_EMODE_TAG,
            flags: 0,
            asset_weight: weight,
        };
        config
    }

    fn fixed_price_bank_and_asset_balance(init: I80F48, maint: I80F48) -> (Bank, Balance) {
        let mut bank = Bank::zeroed();
        bank.config.risk_tier = RiskTier::Collateral;
        bank.config.operational_state = BankOperationalState::Operational;
        bank.config.oracle_setup = OracleSetup::Fixed;
        bank.config.fixed_price = I80F48!(10).into();
        bank.config.asset_weight_init = init.into();
        bank.config.asset_weight_maint = maint.into();
        bank.asset_share_value = I80F48::ONE.into();
        bank.mint_decimals = 0;
        let mut balance = Balance::empty_deactivated();
        balance.set_active(true);
        balance.asset_shares = I80F48!(1).into();
        (bank, balance)
    }

    fn eval_weighted_asset_capturing_cache(
        bank: &Bank,
        balance: &Balance,
        feed: &MarginfiResult<OraclePriceFeedAdapter>,
        requirement: RequirementType,
        emode: &ReconciledEmodeConfig,
        capture_liquidation_cache: bool,
        needs_premium_price: bool,
    ) -> (
        MarginfiResult<(I80F48, I80F48, I80F48, u32)>,
        LiquidationPriceCache,
    ) {
        let mut cache = LiquidationPriceCache::default();
        let result = {
            let mut cache_ref = if capture_liquidation_cache {
                Some(&mut cache)
            } else {
                None
            };
            calc_weighted_asset_value_standalone(
                balance,
                bank,
                feed,
                requirement,
                emode,
                &mut cache_ref,
                0,
                needs_premium_price,
                None,
            )
        };
        (result, cache)
    }

    fn eval_weighted_asset(
        bank: &Bank,
        balance: &Balance,
        feed: &MarginfiResult<OraclePriceFeedAdapter>,
        requirement: RequirementType,
        emode: &ReconciledEmodeConfig,
        capture_liquidation_cache: bool,
        needs_premium_price: bool,
    ) -> MarginfiResult<(I80F48, I80F48, I80F48, u32)> {
        eval_weighted_asset_capturing_cache(
            bank,
            balance,
            feed,
            requirement,
            emode,
            capture_liquidation_cache,
            needs_premium_price,
        )
        .0
    }

    fn stale_oracle_result() -> MarginfiResult<OraclePriceFeedAdapter> {
        Err(error!(MarginfiError::PythPushStalePrice))
    }

    fn confidence_breach_oracle_result() -> MarginfiResult<OraclePriceFeedAdapter> {
        Err(error!(MarginfiError::OracleMaxConfidenceExceeded))
    }

    fn healthy_fixed_oracle_result(bank: &Bank) -> MarginfiResult<OraclePriceFeedAdapter> {
        OraclePriceFeedAdapter::try_from_bank(bank, &[], &Clock::default())
    }

    struct OracleFailureCase {
        name: &'static str,
        weight_init: I80F48,
        weight_maint: I80F48,
        requirement: RequirementType,
        with_emode_boost: bool,
        capture_liquidation_cache: bool,
        oracle_result_fn: fn() -> MarginfiResult<OraclePriceFeedAdapter>,
        expected_error: MarginfiError,
        expect_soft_zero: bool,
        needs_premium_price: bool,
    }

    #[test]
    fn oracle_failure_policy_matrix() {
        use RequirementType::{Equity, Initial, Maintenance};

        let zero = I80F48::ZERO;
        let half_weight = I80F48!(0.5);
        let no_emode_config = ReconciledEmodeConfig::default();
        let boosted_emode_config = emode_config_boosting_tag(half_weight);

        let cases = [
            OracleFailureCase {
                name: "zero weight, Maintenance, stale, premium price needed",
                weight_init: zero,
                weight_maint: zero,
                requirement: Maintenance,
                with_emode_boost: false,
                capture_liquidation_cache: false,
                oracle_result_fn: stale_oracle_result,
                expected_error: MarginfiError::PythPushStalePrice,
                expect_soft_zero: true,
                needs_premium_price: true,
            },
            OracleFailureCase {
                name: "zero weight, Maintenance, stale",
                weight_init: zero,
                weight_maint: zero,
                requirement: Maintenance,
                with_emode_boost: false,
                capture_liquidation_cache: false,
                oracle_result_fn: stale_oracle_result,
                expected_error: MarginfiError::PythPushStalePrice,
                expect_soft_zero: true,
                needs_premium_price: false,
            },
            OracleFailureCase {
                name: "zero weight, Initial, adapter confidence error",
                weight_init: zero,
                weight_maint: zero,
                requirement: Initial,
                with_emode_boost: false,
                capture_liquidation_cache: false,
                oracle_result_fn: confidence_breach_oracle_result,
                expected_error: MarginfiError::OracleMaxConfidenceExceeded,
                expect_soft_zero: true,
                needs_premium_price: false,
            },
            OracleFailureCase {
                name: "positive weight, Initial, stale (existing soft-zero)",
                weight_init: half_weight,
                weight_maint: half_weight,
                requirement: Initial,
                with_emode_boost: false,
                capture_liquidation_cache: false,
                oracle_result_fn: stale_oracle_result,
                expected_error: MarginfiError::PythPushStalePrice,
                expect_soft_zero: true,
                needs_premium_price: false,
            },
            OracleFailureCase {
                name: "positive weight, Maintenance",
                weight_init: half_weight,
                weight_maint: half_weight,
                requirement: Maintenance,
                with_emode_boost: false,
                capture_liquidation_cache: false,
                oracle_result_fn: stale_oracle_result,
                expected_error: MarginfiError::PythPushStalePrice,
                expect_soft_zero: false,
                needs_premium_price: false,
            },
            OracleFailureCase {
                name: "zero Initial only, Maintenance",
                weight_init: zero,
                weight_maint: half_weight,
                requirement: Maintenance,
                with_emode_boost: false,
                capture_liquidation_cache: false,
                oracle_result_fn: stale_oracle_result,
                expected_error: MarginfiError::PythPushStalePrice,
                expect_soft_zero: false,
                needs_premium_price: false,
            },
            OracleFailureCase {
                name: "e-mode boost, Maintenance",
                weight_init: zero,
                weight_maint: zero,
                requirement: Maintenance,
                with_emode_boost: true,
                capture_liquidation_cache: false,
                oracle_result_fn: stale_oracle_result,
                expected_error: MarginfiError::PythPushStalePrice,
                expect_soft_zero: false,
                needs_premium_price: false,
            },
            OracleFailureCase {
                name: "Equity, adapter confidence error",
                weight_init: zero,
                weight_maint: zero,
                requirement: Equity,
                with_emode_boost: false,
                capture_liquidation_cache: false,
                oracle_result_fn: confidence_breach_oracle_result,
                expected_error: MarginfiError::OracleMaxConfidenceExceeded,
                expect_soft_zero: false,
                needs_premium_price: false,
            },
            OracleFailureCase {
                name: "receivership capture",
                weight_init: zero,
                weight_maint: zero,
                requirement: Maintenance,
                with_emode_boost: false,
                capture_liquidation_cache: true,
                oracle_result_fn: stale_oracle_result,
                expected_error: MarginfiError::PythPushStalePrice,
                expect_soft_zero: false,
                needs_premium_price: false,
            },
        ];

        for case in cases {
            let (mut bank, balance) =
                fixed_price_bank_and_asset_balance(case.weight_init, case.weight_maint);
            let emode = if case.with_emode_boost {
                bank.emode.emode_tag = BOOSTED_COLLATERAL_EMODE_TAG;
                &boosted_emode_config
            } else {
                &no_emode_config
            };
            let feed_result = (case.oracle_result_fn)();
            assert!(feed_result.is_err(), "{}: test feed must fail", case.name);
            let expected_code = u32::from(case.expected_error);
            let result = eval_weighted_asset(
                &bank,
                &balance,
                &feed_result,
                case.requirement,
                emode,
                case.capture_liquidation_cache,
                case.needs_premium_price,
            );
            let name = case.name;
            if case.expect_soft_zero {
                let (value, health_price, premium_price, oracle_err_code) =
                    result.unwrap_or_else(|e| panic!("{name}: {e:?}"));
                assert_eq!(
                    (value, health_price, premium_price),
                    (zero, zero, zero),
                    "{name}"
                );
                assert_eq!(oracle_err_code, expected_code, "{name}: err_code");
            } else {
                let err = result.expect_err(name);
                assert_eq!(
                    crate::errors::extract_anchor_error_code(&err),
                    expected_code,
                    "{name}: error"
                );
            }
        }
    }

    #[test]
    fn zero_weight_asset_with_healthy_oracle_keeps_price() {
        let (bank, balance) = fixed_price_bank_and_asset_balance(I80F48::ZERO, I80F48::ZERO);
        let feed = healthy_fixed_oracle_result(&bank);
        for (capture, premium) in [(false, false), (false, true), (true, false)] {
            let (result, cache) = eval_weighted_asset_capturing_cache(
                &bank,
                &balance,
                &feed,
                RequirementType::Maintenance,
                &ReconciledEmodeConfig::default(),
                capture,
                premium,
            );
            let (value, health_price, premium_price, oracle_err_code) = result.unwrap();
            assert_eq!(value, I80F48::ZERO);
            if capture {
                assert!(health_price > I80F48::ZERO);
            } else {
                assert_eq!(health_price, I80F48!(10));
            }
            assert_eq!(
                premium_price,
                if premium { I80F48!(10) } else { I80F48::ZERO }
            );
            assert_eq!(oracle_err_code, 0);
            if capture {
                let _captured = cache
                    .get_price(OraclePriceType::RealTime, 0)
                    .expect("Maintenance price must be captured even at zero weight");
            }
        }
    }

    #[test]
    fn premium_price_is_unbiased_while_health_keeps_the_band() {
        use crate::state::price::{PythPushOraclePriceFeed, ScopePriceFeed};
        use pyth_solana_receiver_sdk::price_update::{
            PriceFeedMessage, PriceUpdateV2, VerificationLevel,
        };

        let update = PriceUpdateV2 {
            write_authority: Pubkey::new_unique(),
            verification_level: VerificationLevel::Full,
            price_message: PriceFeedMessage {
                feed_id: [0; 32],
                price: 100,
                conf: 1,
                exponent: 0,
                publish_time: 0,
                prev_publish_time: 0,
                ema_price: 100,
                ema_conf: 1,
            },
            posted_slot: 0,
        };
        let mut data = Vec::new();
        update.try_serialize(&mut data).unwrap();
        let key = Pubkey::new_unique();
        let owner = pyth_solana_receiver_sdk::id();
        let mut lamports = 1;
        let ai = AccountInfo::new(&key, false, false, &mut lamports, &mut data, &owner, false);
        let pyth = PythPushOraclePriceFeed::load_checked(&ai, &Clock::default(), 100).unwrap();
        let feeds = [
            OraclePriceFeedAdapter::Scope(ScopePriceFeed::new_for_tests(I80F48!(100), true)),
            OraclePriceFeedAdapter::PythPushOracle(pyth),
        ];
        let (mut bank, balance) = fixed_price_bank_and_asset_balance(I80F48::ONE, I80F48::ONE);
        bank.config.oracle_max_confidence = u32::MAX;
        let emode = ReconciledEmodeConfig::default();

        for feed in feeds {
            let feed = Ok(feed);
            for requirement in [RequirementType::Initial, RequirementType::Maintenance] {
                let (result, cache) = eval_weighted_asset_capturing_cache(
                    &bank,
                    &balance,
                    &feed,
                    requirement,
                    &emode,
                    true,
                    true,
                );
                let (value, health_price, premium_price, err_code) = result.unwrap();
                assert_eq!(err_code, 0);
                assert!(health_price < I80F48!(100));
                assert_eq!(value, health_price);
                assert_eq!(premium_price, I80F48!(100));

                let cached = cache
                    .get_price(requirement.get_oracle_price_type(), 0)
                    .unwrap();
                bank.cache.liquidation_price_rt = cached.price.into();
                bank.cache.liquidation_price_rt_confidence = cached.confidence.into();
                bank.cache.liquidation_price_twap = cached.price.into();
                bank.cache.liquidation_price_twap_confidence = cached.confidence.into();
                assert_eq!(
                    calc_weighted_asset_value_cached_standalone(
                        &balance,
                        &bank,
                        requirement,
                        get_cached_price_with_confidence(&bank, requirement),
                        &emode
                    )
                    .unwrap(),
                    (value, health_price, premium_price)
                );

                let (uncached, _, uncached_premium, _) =
                    eval_weighted_asset(&bank, &balance, &feed, requirement, &emode, false, true)
                        .unwrap();
                assert_eq!(uncached, value);
                assert_eq!(uncached_premium, premium_price);
            }

            bank.config.operational_state = BankOperationalState::ReduceOnly;
            let (value, health_price, premium_price, _) = eval_weighted_asset(
                &bank,
                &balance,
                &feed,
                RequirementType::Initial,
                &emode,
                false,
                true,
            )
            .unwrap();
            assert_eq!((value, health_price), (I80F48::ZERO, I80F48::ZERO));
            assert_eq!(premium_price, I80F48!(100));
            bank.config.operational_state = BankOperationalState::Operational;
        }
    }

    #[test]
    fn extract_anchor_error_code_covers_all_error_variants() {
        use anchor_lang::error::Error;
        use anchor_lang::solana_program::program_error::ProgramError;
        let anchor: Error = error!(MarginfiError::OracleMaxConfidenceExceeded);
        assert_eq!(
            crate::errors::extract_anchor_error_code(&anchor),
            u32::from(MarginfiError::OracleMaxConfidenceExceeded)
        );
        let custom: Error = ProgramError::Custom(7731).into();
        assert_eq!(crate::errors::extract_anchor_error_code(&custom), 7731);
        let non_custom: Error = ProgramError::InvalidArgument.into();
        assert_eq!(
            crate::errors::extract_anchor_error_code(&non_custom),
            u32::from(MarginfiError::InternalLogicError)
        );
    }

    #[test]
    fn cb_gate_resolves_known_weights_without_reconciling_emode() {
        let account = MarginfiAccount::zeroed();
        let group = MarginfiGroup::default();
        for (risk_tier, weight, skip) in [
            (RiskTier::Collateral, I80F48::ONE, false),
            (RiskTier::Isolated, I80F48::ZERO, true),
        ] {
            let (mut bank, balance) = fixed_price_bank_and_asset_balance(weight, weight);
            bank.config.risk_tier = risk_tier;
            let mut emode_cache = None;
            assert_eq!(
                cb_gate_can_skip_leg(&account, &group, &[], &balance, &bank, &mut emode_cache),
                skip
            );
            assert!(emode_cache.is_none());
        }
    }

    #[test]
    fn has_zero_effective_asset_weight_cases() {
        let maint = RequirementType::Maintenance;
        let no_boost = ReconciledEmodeConfig::default();
        let (mut bank, mut balance) =
            fixed_price_bank_and_asset_balance(I80F48::ZERO, I80F48::ZERO);
        assert!(has_zero_effective_asset_weight(
            &balance, &bank, maint, &no_boost
        ));

        bank.config.asset_weight_maint = I80F48!(0.4).into();
        assert!(!has_zero_effective_asset_weight(
            &balance, &bank, maint, &no_boost
        ));
        bank.config.asset_weight_maint = I80F48::ZERO.into();

        balance.asset_shares = I80F48::ZERO.into();
        balance.liability_shares = I80F48!(1).into();
        assert!(!has_zero_effective_asset_weight(
            &balance, &bank, maint, &no_boost
        ));
        balance.liability_shares = I80F48::ZERO.into();
        balance.asset_shares = I80F48!(1).into();

        bank.emode.emode_tag = BOOSTED_COLLATERAL_EMODE_TAG;
        let boosted_emode_config = emode_config_boosting_tag(I80F48!(0.5));
        assert!(!has_zero_effective_asset_weight(
            &balance,
            &bank,
            maint,
            &boosted_emode_config
        ));

        bank.config.risk_tier = RiskTier::Isolated;
        assert!(has_zero_effective_asset_weight(
            &balance,
            &bank,
            maint,
            &boosted_emode_config
        ));
        balance.asset_shares = I80F48::ZERO.into();
        balance.liability_shares = I80F48::ONE.into();
        assert!(!has_zero_effective_asset_weight(
            &balance,
            &bank,
            maint,
            &boosted_emode_config
        ));
    }

    /// Exercise the real reconciliation iterator with bank accounts and active liabilities.
    fn reconcile_test_liabilities(
        banks: &[Bank],
        group: &MarginfiGroup,
        requirement: RequirementType,
    ) -> ReconciledEmodeConfig {
        let mut lending_account = LendingAccount::zeroed();
        let keys: Vec<Pubkey> = banks.iter().map(|_| Pubkey::new_unique()).collect();
        let mut lamports = vec![1; banks.len()];
        // AccountLoader expects the payload to be aligned for zero-copy access.
        let mut data = vec![vec![0u64; 1 + std::mem::size_of::<Bank>() / 8]; banks.len()];

        for (i, bank) in banks.iter().enumerate() {
            let bytes: &mut [u8] = bytemuck::cast_slice_mut(&mut data[i]);
            bytes[..8].copy_from_slice(<Bank as anchor_lang::Discriminator>::DISCRIMINATOR);
            bytes[8..].copy_from_slice(bytemuck::bytes_of(bank));
            lending_account.balances[i].set_active(true);
            lending_account.balances[i].bank_pk = keys[i];
            lending_account.balances[i].liability_shares = I80F48::ONE.into();
        }

        let accounts: Vec<AccountInfo<'_>> = keys
            .iter()
            .zip(lamports.iter_mut())
            .zip(data.iter_mut())
            .map(|((key, lamports), data)| {
                AccountInfo::new(
                    key,
                    false,
                    false,
                    lamports,
                    bytemuck::cast_slice_mut(data),
                    &crate::ID,
                    false,
                )
            })
            .collect();
        let maint_leverage = matches!(requirement, RequirementType::Initial)
            .then(|| u32_to_basis(group.same_asset_emode_maint_leverage));
        EmodeConfigIterator::new(
            &lending_account,
            &accounts,
            true,
            requirement,
            same_asset_leverage_for_requirement(requirement, group),
            maint_leverage,
        )
        .reconcile()
    }

    fn same_asset_test_group(init: I80F48, maint: I80F48) -> MarginfiGroup {
        MarginfiGroup {
            same_asset_emode_init_leverage: basis_to_u32(init),
            same_asset_emode_maint_leverage: basis_to_u32(maint),
            ..Default::default()
        }
    }

    #[test]
    fn same_asset_initial_weight_is_capped_using_both_liability_minima() {
        let mint = Pubkey::new_unique();
        let oracle = Pubkey::new_unique();
        let mut a = same_asset_eligible_bank(mint, oracle, I80F48!(1.2));
        a.config.liability_weight_maint = I80F48!(1.1).into();
        let mut b = same_asset_eligible_bank(mint, oracle, I80F48!(1.3));
        b.config.liability_weight_maint = I80F48!(1.0).into();
        let group = same_asset_test_group(I80F48!(2), I80F48!(2.1));

        let initial = reconcile_test_liabilities(&[a, b], &group, RequirementType::Initial);
        let maintenance = reconcile_test_liabilities(&[a, b], &group, RequirementType::Maintenance);
        assert!(initial.same_asset.is_enabled());
        assert!(maintenance.same_asset.is_enabled());
        // The initial minimum is bank A (1.2), but the maintenance minimum is bank B (1.0).
        // The uncapped initial weight is 0.6; maintenance is approximately 1 - 1 / 2.1.
        assert!((initial.same_asset.asset_weight - I80F48!(0.52381)).abs() < I80F48!(0.00001));
        assert_eq!(
            initial.same_asset.asset_weight,
            maintenance.same_asset.asset_weight
        );
        let reversed = reconcile_test_liabilities(&[b, a], &group, RequirementType::Initial);
        assert_eq!(
            initial.same_asset.asset_weight,
            reversed.same_asset.asset_weight
        );

        // With 205 collateral and debts of 99 and 1, the previously uncapped initial weight
        // would yield positive health (123 - 120.1). The cap rejects that position.
        let initial_health = I80F48!(205) * initial.same_asset.asset_weight
            - (I80F48!(99) * I80F48!(1.2) + I80F48!(1.3));
        assert!(initial_health < I80F48::ZERO);
    }

    #[test]
    fn same_asset_initial_weight_preserves_valid_configs_and_handles_disabled_maintenance() {
        let mut bank =
            same_asset_eligible_bank(Pubkey::new_unique(), Pubkey::new_unique(), I80F48!(1));
        bank.config.risk_tier = RiskTier::Collateral;
        bank.config.operational_state = BankOperationalState::Operational;
        bank.config.asset_weight_init = I80F48!(0.4).into();
        let group = same_asset_test_group(I80F48!(2), I80F48!(3));
        let initial = reconcile_test_liabilities(&[bank], &group, RequirementType::Initial);
        let maintenance = reconcile_test_liabilities(&[bank], &group, RequirementType::Maintenance);
        assert!((initial.same_asset.asset_weight - I80F48!(0.5)).abs() < I80F48!(0.00001));
        assert!((maintenance.same_asset.asset_weight - I80F48!(0.666667)).abs() < I80F48!(0.00001));

        // A one-sided legacy or invalid group must not grant an initial-only boost.
        let disabled_maint = same_asset_test_group(I80F48!(2), I80F48!(1));
        let initial =
            reconcile_test_liabilities(&[bank], &disabled_maint, RequirementType::Initial);
        assert_eq!(initial.same_asset.asset_weight, I80F48::ZERO);
        assert_eq!(
            bank.get_asset_weight(RequirementType::Initial, &initial),
            I80F48!(0.4)
        );

        let mut ineligible = bank;
        ineligible.update_flag(false, BANK_SAME_ASSET_EMODE_ELIGIBLE);
        let initial =
            reconcile_test_liabilities(&[bank, ineligible], &group, RequirementType::Initial);
        assert!(!initial.same_asset.is_enabled());
    }

    #[test]
    fn test_calc_asset_value() {
        assert_eq!(
            calc_value(I80F48!(10_000_000), I80F48!(1_000_000), 6, None).unwrap(),
            I80F48!(10_000_000)
        );

        assert_eq!(
            calc_value(I80F48!(1_000_000_000), I80F48!(10_000_000), 9, None).unwrap(),
            I80F48!(10_000_000)
        );

        assert_eq!(
            calc_value(I80F48!(1_000_000_000), I80F48!(10_000_000), 9, None).unwrap(),
            I80F48!(10_000_000)
        );
    }

    #[test]
    fn get_asset_weight_applies_to_matching_collateral_only() {
        let mint = Pubkey::new_unique();
        let mut bank = Bank::zeroed();
        bank.mint = mint;
        bank.config.risk_tier = RiskTier::Collateral;
        bank.config.operational_state = BankOperationalState::Operational;
        bank.config.oracle_setup = OracleSetup::PythPushOracle;
        bank.config.oracle_keys[0] = Pubkey::new_unique();
        bank.update_flag(true, BANK_SAME_ASSET_EMODE_ELIGIBLE);

        let mut reconciled = ReconciledEmodeConfig::default();
        reconciled.same_asset.mint = mint;
        reconciled.same_asset.oracle_key = bank.config.oracle_keys[0];
        reconciled.same_asset.feed_family = Some(OracleFeedFamily::PythPush);
        reconciled.same_asset.asset_weight = I80F48!(0.99);

        assert_eq!(
            bank.get_asset_weight(RequirementType::Initial, &reconciled),
            I80F48!(0.99)
        );

        bank.config.asset_weight_init = I80F48!(1).into();
        assert_eq!(
            bank.get_asset_weight(RequirementType::Initial, &reconciled),
            I80F48!(1)
        );
        bank.config.asset_weight_init = I80F48!(0).into();

        bank.update_flag(false, BANK_SAME_ASSET_EMODE_ELIGIBLE);
        assert_eq!(
            bank.get_asset_weight(RequirementType::Initial, &reconciled),
            I80F48::ZERO
        );
        bank.update_flag(true, BANK_SAME_ASSET_EMODE_ELIGIBLE);

        bank.config.risk_tier = RiskTier::Isolated;
        assert_eq!(
            bank.get_asset_weight(RequirementType::Initial, &reconciled),
            I80F48::ZERO
        );
        bank.config.risk_tier = RiskTier::Collateral;

        bank.config.oracle_keys[0] = Pubkey::new_unique();
        assert_eq!(
            bank.get_asset_weight(RequirementType::Initial, &reconciled),
            I80F48::ZERO
        );
        bank.config.oracle_keys[0] = reconciled.same_asset.oracle_key;

        bank.config.fixed_price = I80F48!(0.5).into();
        assert_eq!(
            bank.get_asset_weight(RequirementType::Initial, &reconciled),
            I80F48::ZERO
        );
        bank.config.fixed_price = I80F48!(0).into();

        bank.mint = Pubkey::new_unique();
        assert_eq!(
            bank.get_asset_weight(RequirementType::Initial, &reconciled),
            I80F48::ZERO
        );
    }

    #[test]
    fn get_asset_weight_requires_matching_feed_family() {
        let mint = Pubkey::new_unique();
        let mut bank = Bank::zeroed();
        bank.mint = mint;
        bank.config.risk_tier = RiskTier::Collateral;
        bank.config.operational_state = BankOperationalState::Operational;
        bank.config.oracle_setup = OracleSetup::KaminoPythPush;
        bank.config.oracle_keys[0] = Pubkey::new_unique();
        bank.update_flag(true, BANK_SAME_ASSET_EMODE_ELIGIBLE);

        let mut reconciled = ReconciledEmodeConfig::default();
        reconciled.same_asset.mint = mint;
        reconciled.same_asset.oracle_key = bank.config.oracle_keys[0];
        reconciled.same_asset.feed_family = Some(OracleFeedFamily::PythPush);
        reconciled.same_asset.asset_weight = I80F48!(0.99);

        // Integration setups in the same feed family qualify (kToken collateral vs native debt).
        assert_eq!(
            bank.get_asset_weight(RequirementType::Initial, &reconciled),
            I80F48!(0.99)
        );

        bank.config.oracle_setup = OracleSetup::SwitchboardPull;
        assert_eq!(
            bank.get_asset_weight(RequirementType::Initial, &reconciled),
            I80F48::ZERO
        );

        bank.config.oracle_setup = OracleSetup::Fixed;
        assert_eq!(
            bank.get_asset_weight(RequirementType::Initial, &reconciled),
            I80F48::ZERO
        );
    }

    #[test]
    fn get_asset_weight_disabled_when_reconciled_family_missing() {
        let mint = Pubkey::new_unique();
        let mut bank = Bank::zeroed();
        bank.mint = mint;
        bank.config.risk_tier = RiskTier::Collateral;
        bank.config.operational_state = BankOperationalState::Operational;
        bank.config.oracle_setup = OracleSetup::PythPushOracle;
        bank.config.oracle_keys[0] = Pubkey::new_unique();
        bank.update_flag(true, BANK_SAME_ASSET_EMODE_ELIGIBLE);

        let mut reconciled = ReconciledEmodeConfig::default();
        reconciled.same_asset.mint = mint;
        reconciled.same_asset.oracle_key = bank.config.oracle_keys[0];
        reconciled.same_asset.asset_weight = I80F48!(0.99);

        assert_eq!(
            bank.get_asset_weight(RequirementType::Initial, &reconciled),
            I80F48::ZERO
        );
    }

    #[test]
    fn get_asset_weight_respects_reduce_only_and_equity_disable_behavior() {
        let mint = Pubkey::new_unique();
        let mut bank = Bank::zeroed();
        bank.mint = mint;
        bank.config.risk_tier = RiskTier::Collateral;
        bank.config.operational_state = BankOperationalState::ReduceOnly;
        bank.config.oracle_setup = OracleSetup::PythPushOracle;
        bank.config.oracle_keys[0] = Pubkey::new_unique();
        bank.update_flag(true, BANK_SAME_ASSET_EMODE_ELIGIBLE);

        let mut reconciled = ReconciledEmodeConfig::default();
        reconciled.same_asset.mint = mint;
        reconciled.same_asset.oracle_key = bank.config.oracle_keys[0];
        reconciled.same_asset.feed_family = Some(OracleFeedFamily::PythPush);
        reconciled.same_asset.asset_weight = I80F48!(0.99);

        assert_eq!(
            bank.get_asset_weight(RequirementType::Initial, &reconciled),
            I80F48::ZERO
        );
        assert_eq!(
            bank.get_asset_weight(RequirementType::Maintenance, &reconciled),
            I80F48!(0.99)
        );
        assert_eq!(
            bank.get_asset_weight(RequirementType::Equity, &reconciled),
            I80F48::ONE
        );
    }

    /// Collateral bank of one token at $100 with a 1% static confidence band.
    fn banded_collateral(
        operational_state: BankOperationalState,
    ) -> (Bank, Balance, MarginfiResult<OraclePriceFeedAdapter>) {
        let mut bank = Bank::zeroed();
        bank.config.risk_tier = RiskTier::Collateral;
        bank.config.operational_state = operational_state;
        bank.config.oracle_setup = OracleSetup::Scope;
        bank.config.oracle_max_confidence = u32::MAX / 100;
        bank.config.asset_weight_init = I80F48!(1).into();
        bank.config.asset_weight_maint = I80F48!(1).into();
        bank.asset_share_value = I80F48!(1).into();
        bank.cache.liquidation_price_rt = I80F48!(100).into();
        bank.cache.liquidation_price_rt_confidence = I80F48!(1).into();

        let mut balance = Balance::empty_deactivated();
        balance.set_active(true);
        balance.asset_shares = I80F48!(1).into();

        let feed = crate::state::price::ScopePriceFeed::new_for_tests(I80F48!(100), true);
        (bank, balance, Ok(OraclePriceFeedAdapter::Scope(feed)))
    }

    /// A Pyth push feed with the given raw spot and EMA prices and confidences (exponent 0).
    fn spot_test_pyth_feed(
        spot: i64,
        spot_conf: u64,
        ema: i64,
        ema_conf: u64,
    ) -> MarginfiResult<OraclePriceFeedAdapter> {
        use crate::state::price::PythPushOraclePriceFeed;
        use pyth_solana_receiver_sdk::price_update::{
            PriceFeedMessage, PriceUpdateV2, VerificationLevel,
        };

        let update = PriceUpdateV2 {
            write_authority: Pubkey::new_unique(),
            verification_level: VerificationLevel::Full,
            price_message: PriceFeedMessage {
                feed_id: [0; 32],
                price: spot,
                conf: spot_conf,
                exponent: 0,
                publish_time: 0,
                prev_publish_time: 0,
                ema_price: ema,
                ema_conf,
            },
            posted_slot: 0,
        };
        let mut data = Vec::new();
        update.try_serialize(&mut data).unwrap();
        let key = Pubkey::new_unique();
        let owner = pyth_solana_receiver_sdk::id();
        let mut lamports = 1;
        let ai = AccountInfo::new(&key, false, false, &mut lamports, &mut data, &owner, false);
        let feed = PythPushOraclePriceFeed::load_checked(&ai, &Clock::default(), 100).unwrap();
        Ok(OraclePriceFeedAdapter::PythPushOracle(feed))
    }

    /// One token of collateral (weights 0.8/0.9) or debt (weights 1.25/1.1), 0 decimals.
    fn spot_test_bank_and_balance(side: BalanceSide) -> (Bank, Balance) {
        let mut bank = Bank::zeroed();
        bank.config.risk_tier = RiskTier::Collateral;
        bank.config.operational_state = BankOperationalState::Operational;
        bank.config.oracle_setup = OracleSetup::PythPushOracle;
        bank.config.oracle_max_confidence = u32::MAX / 100;
        bank.config.asset_weight_init = I80F48!(0.8).into();
        bank.config.asset_weight_maint = I80F48!(0.9).into();
        bank.config.liability_weight_init = I80F48!(1.25).into();
        bank.config.liability_weight_maint = I80F48!(1.1).into();
        bank.asset_share_value = I80F48!(1).into();
        bank.liability_share_value = I80F48!(1).into();
        bank.total_asset_shares = I80F48!(1).into();

        let mut balance = Balance::empty_deactivated();
        balance.set_active(true);
        match side {
            BalanceSide::Assets => balance.asset_shares = I80F48!(1).into(),
            BalanceSide::Liabilities => balance.liability_shares = I80F48!(1).into(),
        }
        (bank, balance)
    }

    fn assert_close(actual: I80F48, expected: I80F48) {
        assert!(
            (actual - expected).abs() < I80F48!(0.000001),
            "{actual} != {expected}"
        );
    }

    /// `(value, spot leg)` of a balance under `requirement`
    fn eval_with_spot(
        bank: &Bank,
        balance: &Balance,
        feed: &MarginfiResult<OraclePriceFeedAdapter>,
        requirement: RequirementType,
    ) -> MarginfiResult<(I80F48, SpotLeg)> {
        let mut leg = SpotLeg::default();
        let (assets, liabilities, _, _, _) = calc_weighted_value_for_balance(
            balance,
            bank,
            feed,
            requirement,
            &ReconciledEmodeConfig::default(),
            &mut None,
            0,
            false,
            Some(&mut leg),
        )?;
        Ok((assets + liabilities, leg))
    }

    #[test]
    fn spot_totals_value_collateral_at_spot_with_initial_weight() {
        let (bank, balance) = spot_test_bank_and_balance(BalanceSide::Assets);
        // Spot $85, EMA $100: Initial counts 0.8 * $100 at the EMA and 0.8 * $85 at spot
        let feed = spot_test_pyth_feed(85, 0, 100, 0);
        let (value, leg) =
            eval_with_spot(&bank, &balance, &feed, RequirementType::Initial).unwrap();
        assert_close(value, I80F48!(80));
        assert_close(leg.asset_value, I80F48!(68));
        assert_eq!(leg.liability_value, I80F48::ZERO);
        assert!(!leg.unpriced);
        // Never above Maintenance at spot: 0.9 * $85
        let (maint, _) =
            eval_with_spot(&bank, &balance, &feed, RequirementType::Maintenance).unwrap();
        assert_close(maint, I80F48!(76.5));
        assert!(leg.asset_value <= maint);
    }

    #[test]
    fn spot_totals_value_debt_at_spot_with_initial_weight() {
        let (bank, balance) = spot_test_bank_and_balance(BalanceSide::Liabilities);
        // Spot $110, EMA $100: Initial counts 1.25 * $100 at the EMA and 1.25 * $110 at spot
        let feed = spot_test_pyth_feed(110, 0, 100, 0);
        let (value, leg) =
            eval_with_spot(&bank, &balance, &feed, RequirementType::Initial).unwrap();
        assert_close(value, I80F48!(125));
        assert_close(leg.liability_value, I80F48!(137.5));
        assert_eq!(leg.asset_value, I80F48::ZERO);
    }

    #[test]
    fn spot_totals_reject_a_spot_confidence_past_the_bank_maximum() {
        // A $10 spot confidence is a $21.20 band after the 2.12 multiple, past the bank's 1%
        // maximum. The EMA's confidence is zero, so Initial health at the EMA still counts $80.
        let feed = spot_test_pyth_feed(100, 10, 100, 0);
        let (bank, balance) = spot_test_bank_and_balance(BalanceSide::Assets);
        assert!(
            eval_with_spot(&bank, &balance, &feed, RequirementType::Maintenance).is_err(),
            "a maintenance read rejects the confidence"
        );
        let (value, leg) =
            eval_with_spot(&bank, &balance, &feed, RequirementType::Initial).unwrap();
        assert_close(value, I80F48!(80));
        // Collateral that could not be liquidated against backs nothing at spot
        assert_eq!(leg.asset_value, I80F48::ZERO);
        assert!(leg.unpriced);

        let mut totals = SpotTotals::default();
        totals
            .add_leg(
                &leg,
                &balance,
                &bank,
                RequirementType::Initial,
                I80F48::ZERO,
                0,
            )
            .unwrap();
        assert!(totals.incomplete);
        assert!(!totals.liability_unpriced, "still a lower bound on health");

        // Debt keeps its EMA value and marks the totals unusable, rather than failing the pass
        let (bank, balance) = spot_test_bank_and_balance(BalanceSide::Liabilities);
        let (value, leg) =
            eval_with_spot(&bank, &balance, &feed, RequirementType::Initial).unwrap();
        assert_close(value, I80F48!(125));
        assert_close(leg.liability_value, value);
        assert!(leg.liability_unpriced);
        assert!(!leg.unpriced);
        let mut totals = SpotTotals::default();
        totals
            .add_leg(
                &leg,
                &balance,
                &bank,
                RequirementType::Initial,
                I80F48::ZERO,
                0,
            )
            .unwrap();
        assert!(totals.incomplete);
        assert!(totals.liability_unpriced);
    }

    #[test]
    fn spot_totals_cap_an_accepted_spot_band_at_five_percent() {
        // With a 25% maximum the $21.20 band is accepted, and capped at 5% as in any read: $95
        let feed = spot_test_pyth_feed(100, 10, 100, 0);
        let (mut bank, balance) = spot_test_bank_and_balance(BalanceSide::Assets);
        bank.config.oracle_max_confidence = u32::MAX / 4;
        let (maint, _) =
            eval_with_spot(&bank, &balance, &feed, RequirementType::Maintenance).unwrap();
        let (value, leg) =
            eval_with_spot(&bank, &balance, &feed, RequirementType::Initial).unwrap();
        assert_close(value, I80F48!(80));
        assert_close(leg.asset_value, I80F48!(76));
        assert!(!leg.unpriced);
        assert!(leg.asset_value <= maint);

        let (mut bank, balance) = spot_test_bank_and_balance(BalanceSide::Liabilities);
        bank.config.oracle_max_confidence = u32::MAX / 4;
        let (_, leg) = eval_with_spot(&bank, &balance, &feed, RequirementType::Initial).unwrap();
        assert_close(leg.liability_value, I80F48!(131.25));
    }

    #[test]
    fn spot_totals_accept_exactly_the_spot_reads_maintenance_accepts() {
        // Around each limit (1%, the 10% default and 25%), the integer check must agree with the
        // fixed-point Maintenance read on every confidence
        for (max_confidence, confidences) in [
            (u32::MAX / 100, 40..60u64),
            (0, 460..480u64),
            (u32::MAX / 4, 1170..1190u64),
        ] {
            for (conf, debt) in confidences.flat_map(|conf| [(conf, false), (conf, true)]) {
                let feed = spot_test_pyth_feed(10_000, conf, 10_000, 0);
                let side = if debt {
                    BalanceSide::Liabilities
                } else {
                    BalanceSide::Assets
                };
                let (mut bank, balance) = spot_test_bank_and_balance(side);
                bank.config.oracle_max_confidence = max_confidence;
                let maint_ok =
                    eval_with_spot(&bank, &balance, &feed, RequirementType::Maintenance).is_ok();
                let (_, leg) =
                    eval_with_spot(&bank, &balance, &feed, RequirementType::Initial).unwrap();
                assert_eq!(
                    !(leg.unpriced || leg.liability_unpriced),
                    maint_ok,
                    "max {max_confidence}, conf {conf}, debt {debt}: spot totals and \
                     maintenance disagree"
                );
            }
        }
    }

    #[test]
    fn spot_totals_leave_out_the_init_limit_discount() {
        let (mut bank, balance) = spot_test_bank_and_balance(BalanceSide::Assets);
        // $100 of deposits against a $50 limit halves the Initial weight at the EMA
        bank.config.total_asset_value_init_limit = 50;
        let feed = spot_test_pyth_feed(100, 0, 100, 0);
        let (value, leg) =
            eval_with_spot(&bank, &balance, &feed, RequirementType::Initial).unwrap();
        assert_close(value, I80F48!(40));
        assert_close(leg.asset_value, I80F48!(80));
    }

    #[test]
    fn spot_totals_follow_initial_zero_value_rules() {
        let feed = spot_test_pyth_feed(85, 0, 100, 0);
        for state in [
            BankOperationalState::Paused,
            BankOperationalState::ReduceOnly,
        ] {
            let (mut bank, balance) = spot_test_bank_and_balance(BalanceSide::Assets);
            bank.config.operational_state = state;
            let (value, leg) =
                eval_with_spot(&bank, &balance, &feed, RequirementType::Initial).unwrap();
            assert_eq!((value, leg.asset_value), (I80F48::ZERO, I80F48::ZERO));
            assert!(!leg.unpriced);
        }

        let (mut bank, balance) = spot_test_bank_and_balance(BalanceSide::Assets);
        bank.config.risk_tier = RiskTier::Isolated;
        let (value, leg) =
            eval_with_spot(&bank, &balance, &feed, RequirementType::Initial).unwrap();
        assert_eq!((value, leg.asset_value), (I80F48::ZERO, I80F48::ZERO));
    }

    #[test]
    fn spot_confidence_constants_match_the_risk_engine() {
        use crate::state::price::PythPushOraclePriceFeed;
        use marginfi_type_crate::constants::{CONF_INTERVAL_MULTIPLE, MAX_CONF_INTERVAL};
        // 2.12 and 5% as integers times 100; checked through the feed so the private constants
        // stay in step: a $1 confidence at $100 is a 2.12 band, a $10 one is capped at 5
        let feed = |conf| match spot_test_pyth_feed(100, conf, 100, 0).unwrap() {
            OraclePriceFeedAdapter::PythPushOracle(feed) => feed,
            _ => unreachable!(),
        };
        let read =
            |feed: PythPushOraclePriceFeed| feed.biased_spot_and_ema_x100(PriceBias::Low, u32::MAX);
        assert_eq!(
            read(feed(1)),
            Some((10_000 - 212, 10_000)),
            "CONF_INTERVAL_MULTIPLE"
        );
        assert_eq!(
            read(feed(10)),
            Some((10_000 - 500, 10_000)),
            "MAX_CONF_INTERVAL"
        );
        assert_eq!(
            (CONF_INTERVAL_MULTIPLE * I80F48!(100)).round(),
            I80F48!(212)
        );
        assert_eq!((MAX_CONF_INTERVAL * I80F48!(100)).round(), I80F48!(5));
    }

    #[test]
    fn scale_to_spot_matches_the_ratio_and_refuses_overflow() {
        assert_eq!(scale_to_spot(I80F48!(80), 8_500, 10_000), Some(I80F48!(68)));
        assert_eq!(scale_to_spot(I80F48!(80), 7, 7), Some(I80F48!(80)));
        // Rounds down, like the fixed-point product
        let third = scale_to_spot(I80F48::ONE, 1, 3).unwrap();
        assert!(third <= I80F48::ONE / I80F48!(3));
        assert!(I80F48::ONE / I80F48!(3) - third <= I80F48::DELTA);
        // `ema * spot` past u128 and negative values fall back to the fixed-point path
        assert_eq!(
            scale_to_spot(I80F48!(80), u128::MAX / 2, u128::MAX / 3),
            None
        );
        assert_eq!(scale_to_spot(I80F48!(-1), 2, 1), None);
    }

    #[test]
    fn spot_totals_scale_projected_premium_with_the_debt() {
        use marginfi_type_crate::constants::PREMIUM_ACTIVE;
        let (mut bank, mut balance) = spot_test_bank_and_balance(BalanceSide::Liabilities);
        bank.flags |= PREMIUM_ACTIVE;
        // One token of premium already outstanding, no further accrual
        balance.premium_outstanding = I80F48!(1).into();
        let feed = spot_test_pyth_feed(110, 0, 100, 0);
        let mut leg = SpotLeg::default();
        let (_, value, price, _, _) = calc_weighted_value_for_balance(
            &balance,
            &bank,
            &feed,
            RequirementType::Initial,
            &ReconciledEmodeConfig::default(),
            &mut None,
            0,
            false,
            Some(&mut leg),
        )
        .unwrap();
        let premium =
            calc_premium_liab_value(&balance, &bank, RequirementType::Initial, price, 0).unwrap();
        assert_close(premium, I80F48!(125));
        let mut totals = SpotTotals::default();
        totals
            .add_leg(&leg, &balance, &bank, RequirementType::Initial, premium, 0)
            .unwrap();
        // Principal and premium both at 1.25 * $110
        assert_close(value, I80F48!(125));
        assert_close(totals.liabilities, I80F48!(275));
        let at_spot =
            calc_premium_liab_value(&balance, &bank, RequirementType::Initial, I80F48!(110), 0)
                .unwrap();
        assert_close(totals.liabilities - leg.liability_value, at_spot);
    }

    #[test]
    fn spot_totals_reuse_a_single_price_feed() {
        let (mut bank, balance) = spot_test_bank_and_balance(BalanceSide::Assets);
        bank.config.oracle_setup = OracleSetup::Scope;
        let feed = Ok(OraclePriceFeedAdapter::Scope(
            crate::state::price::ScopePriceFeed::new_for_tests(I80F48!(100), true),
        ));
        let (value, leg) =
            eval_with_spot(&bank, &balance, &feed, RequirementType::Initial).unwrap();
        // The test feed carries a 1% band
        assert_close(value, I80F48!(79.2));
        assert_eq!(leg.asset_value, value);
    }

    #[test]
    fn banded_scope_premium_price_is_unbiased_while_health_keeps_the_band() {
        let raw = I80F48!(100);
        let banded = I80F48!(99);
        let tolerance = I80F48!(0.000001);
        let reconciled = ReconciledEmodeConfig::default();

        // Live, Operational: health takes the Low-biased price, premium the raw one.
        let (bank, balance, feed) = banded_collateral(BankOperationalState::Operational);
        let (value, health_price, premium_price, err_code) = calc_weighted_asset_value_standalone(
            &balance,
            &bank,
            &feed,
            RequirementType::Maintenance,
            &reconciled,
            &mut None,
            0,
            true,
            None,
        )
        .unwrap();
        assert_eq!(err_code, 0);
        assert!((health_price - banded).abs() < tolerance);
        assert_eq!(value, health_price);
        assert_eq!(premium_price, raw);

        // Live, ReduceOnly under Initial: worth nothing for health, raw price for premium.
        let (bank, balance, feed) = banded_collateral(BankOperationalState::ReduceOnly);
        let (value, health_price, premium_price, _) = calc_weighted_asset_value_standalone(
            &balance,
            &bank,
            &feed,
            RequirementType::Initial,
            &reconciled,
            &mut None,
            0,
            true,
            None,
        )
        .unwrap();
        assert_eq!((value, health_price), (I80F48::ZERO, I80F48::ZERO));
        assert_eq!(premium_price, raw);

        // Cached (receivership): same split from the locked price and its confidence.
        let (bank, balance, _) = banded_collateral(BankOperationalState::Operational);
        let (value, health_price, premium_price) = calc_weighted_asset_value_cached_standalone(
            &balance,
            &bank,
            RequirementType::Maintenance,
            get_cached_price_with_confidence(&bank, RequirementType::Maintenance),
            &reconciled,
        )
        .unwrap();
        assert_eq!(health_price, banded);
        assert_eq!(value, banded);
        assert_eq!(premium_price, raw);
    }

    #[test]
    fn paused_bank_assets_confer_no_initial_borrowing_power() {
        let mint = Pubkey::new_unique();
        let mut bank = Bank::zeroed();
        bank.mint = mint;
        bank.config.risk_tier = RiskTier::Collateral;
        bank.config.operational_state = BankOperationalState::Paused;
        bank.config.oracle_setup = OracleSetup::PythPushOracle;
        bank.config.oracle_keys[0] = Pubkey::new_unique();
        bank.update_flag(true, BANK_SAME_ASSET_EMODE_ELIGIBLE);

        let mut balance = Balance::empty_deactivated();
        balance.set_active(true);
        balance.asset_shares = I80F48!(1).into();

        let mut reconciled = ReconciledEmodeConfig::default();
        reconciled.same_asset.mint = mint;
        reconciled.same_asset.oracle_key = bank.config.oracle_keys[0];
        reconciled.same_asset.feed_family = Some(OracleFeedFamily::PythPush);
        reconciled.same_asset.asset_weight = I80F48!(0.99);

        assert_eq!(
            bank.get_asset_weight(RequirementType::Initial, &reconciled),
            I80F48::ZERO
        );
        assert_eq!(
            bank.get_asset_weight(RequirementType::Maintenance, &reconciled),
            I80F48!(0.99)
        );

        let (asset_value, price, premium_price) = calc_weighted_asset_value_cached_standalone(
            &balance,
            &bank,
            RequirementType::Initial,
            get_cached_price_with_confidence(&bank, RequirementType::Initial),
            &reconciled,
        )
        .unwrap();
        assert_eq!(asset_value, I80F48::ZERO);
        assert_eq!(price, I80F48::ZERO);
        assert_eq!(premium_price, I80F48::ZERO);
    }

    #[test]
    fn circuit_broken_bank_assets_keep_their_pre_break_weight() {
        let mint = Pubkey::new_unique();
        let oracle = Pubkey::new_unique();
        let mut reconciled = ReconciledEmodeConfig::default();
        reconciled.same_asset.mint = mint;
        reconciled.same_asset.oracle_key = oracle;
        reconciled.same_asset.feed_family = Some(OracleFeedFamily::PythPush);
        reconciled.same_asset.asset_weight = I80F48!(0.99);

        for pre_break_state in [
            BankOperationalState::Operational,
            BankOperationalState::ReduceOnly,
            BankOperationalState::ReduceOnlyWithBorrowingPower,
            BankOperationalState::Paused,
        ] {
            let mut same_asset_bank = Bank::zeroed();
            same_asset_bank.mint = mint;
            same_asset_bank.config.risk_tier = RiskTier::Collateral;
            same_asset_bank.config.oracle_setup = OracleSetup::PythPushOracle;
            same_asset_bank.config.oracle_keys[0] = oracle;
            same_asset_bank.update_flag(true, BANK_SAME_ASSET_EMODE_ELIGIBLE);
            same_asset_bank.config.operational_state = pre_break_state;
            let mut broken_same_asset_bank = same_asset_bank;
            broken_same_asset_bank.config.operational_state = BankOperationalState::CircuitBroken;
            broken_same_asset_bank.cb_pre_break_state = pre_break_state as u8;

            let (mut bank, balance) = fixed_price_bank_and_asset_balance(I80F48::ONE, I80F48::ONE);
            bank.config.operational_state = pre_break_state;
            bank.cache.liquidation_price_rt = bank.config.fixed_price;
            bank.cache.liquidation_price_twap = bank.config.fixed_price;
            let feed = healthy_fixed_oracle_result(&bank);
            let mut broken_bank = bank;
            broken_bank.config.operational_state = BankOperationalState::CircuitBroken;
            broken_bank.cb_pre_break_state = pre_break_state as u8;
            let live = |bank: &Bank, requirement| {
                calc_weighted_asset_value_standalone(
                    &balance,
                    bank,
                    &feed,
                    requirement,
                    &reconciled,
                    &mut None,
                    0,
                    true,
                    None,
                )
                .unwrap()
            };
            let cached = |bank: &Bank, requirement| {
                calc_weighted_asset_value_cached_standalone(
                    &balance,
                    bank,
                    requirement,
                    get_cached_price_with_confidence(bank, requirement),
                    &reconciled,
                )
                .unwrap()
            };

            for requirement_type in [RequirementType::Initial, RequirementType::Maintenance] {
                let expected_value = if matches!(
                    (pre_break_state, requirement_type),
                    (
                        BankOperationalState::Paused | BankOperationalState::ReduceOnly,
                        RequirementType::Initial
                    )
                ) {
                    I80F48::ZERO
                } else {
                    I80F48!(10)
                };
                assert_eq!(
                    broken_same_asset_bank.get_asset_weight(requirement_type, &reconciled),
                    same_asset_bank.get_asset_weight(requirement_type, &reconciled)
                );
                assert_eq!(live(&broken_bank, requirement_type).0, expected_value);
                assert_eq!(cached(&broken_bank, requirement_type).0, expected_value);
                assert_eq!(
                    live(&broken_bank, requirement_type),
                    live(&bank, requirement_type)
                );
                assert_eq!(
                    cached(&broken_bank, requirement_type),
                    cached(&bank, requirement_type)
                );
            }
        }
    }

    #[test]
    fn propagated_emergency_cached_health_preserves_maintenance_and_equity() {
        let mut bank = Bank::zeroed();
        bank.config.risk_tier = RiskTier::Collateral;
        bank.config.operational_state = BankOperationalState::Operational;
        bank.config.asset_weight_init = I80F48!(0.8).into();
        bank.config.asset_weight_maint = I80F48!(0.9).into();
        bank.asset_share_value = I80F48::ONE.into();
        bank.cache.liquidation_price_rt = I80F48::ONE.into();
        bank.cache.liquidation_price_rt_confidence = I80F48!(0.01).into();
        bank.cache.liquidation_price_twap = I80F48::ONE.into();
        bank.cache.liquidation_price_twap_confidence = I80F48!(0.01).into();
        let mut balance = Balance::empty_deactivated();
        balance.set_active(true);
        balance.asset_shares = I80F48::ONE.into();
        let emode = ReconciledEmodeConfig::default();
        let value = |bank: &Bank, requirement| {
            calc_weighted_asset_value_cached_standalone(
                &balance,
                bank,
                requirement,
                get_cached_price_with_confidence(bank, requirement),
                &emode,
            )
            .unwrap()
            .0
        };
        // Kamino's propagated flag covers the market, not the reserve's own emergency state.
        for (asset_tag, emergency_flag, unrelated_flag) in [
            (
                ASSET_TAG_JUPLEND,
                JUPLEND_EMERGENCY,
                KAMINO_MARKET_EMERGENCY,
            ),
            (ASSET_TAG_KAMINO, KAMINO_MARKET_EMERGENCY, JUPLEND_EMERGENCY),
        ] {
            bank.config.asset_tag = asset_tag;
            bank.flags = 0;
            let maintenance = value(&bank, RequirementType::Maintenance);
            let equity = value(&bank, RequirementType::Equity);
            let initial = calc_weighted_asset_value_cached_standalone(
                &balance,
                &bank,
                RequirementType::Initial,
                get_cached_price_with_confidence(&bank, RequirementType::Initial),
                &emode,
            )
            .unwrap();
            assert!(initial.0 > I80F48::ZERO);
            assert!(initial.1 < initial.2);
            assert_eq!(initial.2, I80F48::ONE);

            bank.flags = unrelated_flag;
            assert_eq!(value(&bank, RequirementType::Initial), initial.0);

            bank.flags = emergency_flag;
            let emergency = calc_weighted_asset_value_cached_standalone(
                &balance,
                &bank,
                RequirementType::Initial,
                get_cached_price_with_confidence(&bank, RequirementType::Initial),
                &emode,
            )
            .unwrap();
            assert_eq!(emergency, (I80F48::ZERO, initial.1, initial.2));
            assert_eq!(value(&bank, RequirementType::Maintenance), maintenance);
            assert_eq!(value(&bank, RequirementType::Equity), equity);
        }
    }

    #[test]
    fn same_asset_leverage_for_requirement_selects_enabled_non_equity_values() {
        let group = MarginfiGroup {
            same_asset_emode_init_leverage: basis_to_u32(I80F48::from_num(1.5)),
            same_asset_emode_maint_leverage: basis_to_u32(I80F48::from_num(2.5)),
            ..Default::default()
        };

        let init_leverage =
            same_asset_leverage_for_requirement(RequirementType::Initial, &group).unwrap();
        assert!(
            (init_leverage - I80F48::from_num(1.5)).abs() < I80F48::from_num(0.000001),
            "expected ~1.5, got {}",
            init_leverage
        );
        let maint_leverage =
            same_asset_leverage_for_requirement(RequirementType::Maintenance, &group).unwrap();
        assert!(
            (maint_leverage - I80F48::from_num(2.5)).abs() < I80F48::from_num(0.000001),
            "expected ~2.5, got {}",
            maint_leverage
        );
        assert_eq!(
            same_asset_leverage_for_requirement(RequirementType::Equity, &group),
            None
        );
        assert_eq!(
            same_asset_leverage_for_requirement(
                RequirementType::Initial,
                &MarginfiGroup {
                    same_asset_emode_init_leverage: basis_to_u32(I80F48::ONE),
                    same_asset_emode_maint_leverage: basis_to_u32(I80F48::from_num(2.5)),
                    ..Default::default()
                },
            ),
            None
        );
    }

    #[test]
    fn same_asset_leverage_treats_legacy_zero_as_disabled() {
        let group = MarginfiGroup {
            same_asset_emode_init_leverage: 0,
            same_asset_emode_maint_leverage: 0,
            ..Default::default()
        };

        assert_eq!(
            same_asset_leverage_for_requirement(RequirementType::Initial, &group),
            None
        );
    }

    #[test]
    fn same_asset_config_enables_when_all_liabilities_share_one_mint() {
        let mint = Pubkey::new_unique();
        let oracle_key = Pubkey::new_unique();
        let mut shared_mint = None;
        let mut shared_oracle_key = None;
        let mut shared_feed_family = None;
        let mut shared_fixed_price = None;
        let mut lowest_liab_weight = None;
        let bank_a = same_asset_eligible_bank(mint, oracle_key, I80F48!(1.00));
        let bank_b = same_asset_eligible_bank(mint, oracle_key, I80F48!(1.05));

        assert!(update_reconciled_same_asset_config(
            &mut shared_mint,
            &mut shared_oracle_key,
            &mut shared_feed_family,
            &mut shared_fixed_price,
            &mut lowest_liab_weight,
            &bank_a,
            bank_a.mint,
            I80F48!(1.00),
        ));
        assert!(update_reconciled_same_asset_config(
            &mut shared_mint,
            &mut shared_oracle_key,
            &mut shared_feed_family,
            &mut shared_fixed_price,
            &mut lowest_liab_weight,
            &bank_b,
            bank_b.mint,
            I80F48!(1.05),
        ));

        assert_eq!(shared_mint, Some(mint));
        assert_eq!(shared_oracle_key, Some(oracle_key));
        assert_eq!(lowest_liab_weight, Some(I80F48!(1.00)));
        assert_eq!(
            compute_same_asset_emode_weight(I80F48::from_num(100), lowest_liab_weight.unwrap()),
            compute_same_asset_emode_weight(I80F48::from_num(100), I80F48!(1.00))
        );
    }

    #[test]
    fn same_asset_config_disables_when_fixed_price_diverges() {
        let mint = Pubkey::new_unique();
        let oracle_key = Pubkey::new_unique();
        let mut shared_mint = None;
        let mut shared_oracle_key = None;
        let mut shared_feed_family = None;
        let mut shared_fixed_price = None;
        let mut lowest_liab_weight = None;
        let mut bank_a = same_asset_eligible_bank(mint, oracle_key, I80F48!(1.00));
        bank_a.config.fixed_price = I80F48!(0.90).into();
        let mut bank_b = same_asset_eligible_bank(mint, oracle_key, I80F48!(1.00));
        bank_b.config.fixed_price = I80F48!(0.95).into();

        assert!(update_reconciled_same_asset_config(
            &mut shared_mint,
            &mut shared_oracle_key,
            &mut shared_feed_family,
            &mut shared_fixed_price,
            &mut lowest_liab_weight,
            &bank_a,
            bank_a.mint,
            I80F48!(1.00),
        ));
        assert!(!update_reconciled_same_asset_config(
            &mut shared_mint,
            &mut shared_oracle_key,
            &mut shared_feed_family,
            &mut shared_fixed_price,
            &mut lowest_liab_weight,
            &bank_b,
            bank_b.mint,
            I80F48!(1.00),
        ));
        assert_eq!(lowest_liab_weight, None);
    }

    #[test]
    fn same_asset_config_disables_when_liability_mints_diverge() {
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let oracle_key = Pubkey::new_unique();
        let mut shared_mint = None;
        let mut shared_oracle_key = None;
        let mut shared_feed_family = None;
        let mut shared_fixed_price = None;
        let mut lowest_liab_weight = None;
        let bank_a = same_asset_eligible_bank(mint_a, oracle_key, I80F48!(1.00));
        let bank_b = same_asset_eligible_bank(mint_b, oracle_key, I80F48!(1.00));

        assert!(update_reconciled_same_asset_config(
            &mut shared_mint,
            &mut shared_oracle_key,
            &mut shared_feed_family,
            &mut shared_fixed_price,
            &mut lowest_liab_weight,
            &bank_a,
            bank_a.mint,
            I80F48!(1.00),
        ));
        assert!(!update_reconciled_same_asset_config(
            &mut shared_mint,
            &mut shared_oracle_key,
            &mut shared_feed_family,
            &mut shared_fixed_price,
            &mut lowest_liab_weight,
            &bank_b,
            bank_b.mint,
            I80F48!(1.00),
        ));

        assert_eq!(shared_mint, Some(mint_a));
        assert_eq!(lowest_liab_weight, None);
    }

    #[test]
    fn same_asset_config_disables_when_liability_oracles_diverge() {
        let mint = Pubkey::new_unique();
        let mut shared_mint = None;
        let mut shared_oracle_key = None;
        let mut shared_feed_family = None;
        let mut shared_fixed_price = None;
        let mut lowest_liab_weight = None;
        let bank_a = same_asset_eligible_bank(mint, Pubkey::new_unique(), I80F48!(1.00));
        let bank_b = same_asset_eligible_bank(mint, Pubkey::new_unique(), I80F48!(1.00));

        assert!(update_reconciled_same_asset_config(
            &mut shared_mint,
            &mut shared_oracle_key,
            &mut shared_feed_family,
            &mut shared_fixed_price,
            &mut lowest_liab_weight,
            &bank_a,
            bank_a.mint,
            I80F48!(1.00),
        ));
        assert!(!update_reconciled_same_asset_config(
            &mut shared_mint,
            &mut shared_oracle_key,
            &mut shared_feed_family,
            &mut shared_fixed_price,
            &mut lowest_liab_weight,
            &bank_b,
            bank_b.mint,
            I80F48!(1.00),
        ));

        assert_eq!(shared_mint, Some(mint));
        assert_eq!(lowest_liab_weight, None);
    }

    #[test]
    fn same_asset_config_disables_when_liability_feed_families_diverge() {
        let mint = Pubkey::new_unique();
        let oracle_key = Pubkey::new_unique();
        let mut shared_mint = None;
        let mut shared_oracle_key = None;
        let mut shared_feed_family = None;
        let mut shared_fixed_price = None;
        let mut lowest_liab_weight = None;
        let bank_a = same_asset_eligible_bank(mint, oracle_key, I80F48!(1.00));
        let mut bank_b = same_asset_eligible_bank(mint, oracle_key, I80F48!(1.00));
        bank_b.config.oracle_setup = OracleSetup::SwitchboardPull;

        assert!(update_reconciled_same_asset_config(
            &mut shared_mint,
            &mut shared_oracle_key,
            &mut shared_feed_family,
            &mut shared_fixed_price,
            &mut lowest_liab_weight,
            &bank_a,
            bank_a.mint,
            I80F48!(1.00),
        ));
        assert!(!update_reconciled_same_asset_config(
            &mut shared_mint,
            &mut shared_oracle_key,
            &mut shared_feed_family,
            &mut shared_fixed_price,
            &mut lowest_liab_weight,
            &bank_b,
            bank_b.mint,
            I80F48!(1.00),
        ));

        assert_eq!(shared_feed_family, Some(OracleFeedFamily::PythPush));
        assert_eq!(lowest_liab_weight, None);
    }

    #[test]
    fn same_asset_config_disables_when_liability_setup_has_no_feed_family() {
        let mint = Pubkey::new_unique();
        let oracle_key = Pubkey::new_unique();
        let mut shared_mint = None;
        let mut shared_oracle_key = None;
        let mut shared_feed_family = None;
        let mut shared_fixed_price = None;
        let mut lowest_liab_weight = None;
        let mut bank = same_asset_eligible_bank(mint, oracle_key, I80F48!(1.00));
        bank.config.oracle_setup = OracleSetup::Fixed;

        assert!(!update_reconciled_same_asset_config(
            &mut shared_mint,
            &mut shared_oracle_key,
            &mut shared_feed_family,
            &mut shared_fixed_price,
            &mut lowest_liab_weight,
            &bank,
            bank.mint,
            I80F48!(1.00),
        ));
        assert_eq!(shared_mint, None);
        assert_eq!(shared_feed_family, None);
        assert_eq!(lowest_liab_weight, None);
    }

    #[test]
    fn same_asset_config_disables_when_liability_uses_integration_setup() {
        let mint = Pubkey::new_unique();
        let oracle_key = Pubkey::new_unique();
        let mut shared_mint = None;
        let mut shared_oracle_key = None;
        let mut shared_feed_family = None;
        let mut shared_fixed_price = None;
        let mut lowest_liab_weight = None;
        let mut bank = same_asset_eligible_bank(mint, oracle_key, I80F48!(1.00));
        bank.config.oracle_setup = OracleSetup::KaminoPythPush;

        assert!(!update_reconciled_same_asset_config(
            &mut shared_mint,
            &mut shared_oracle_key,
            &mut shared_feed_family,
            &mut shared_fixed_price,
            &mut lowest_liab_weight,
            &bank,
            bank.mint,
            I80F48!(1.00),
        ));
        assert_eq!(shared_mint, None);
        assert_eq!(shared_feed_family, None);
        assert_eq!(lowest_liab_weight, None);
    }

    #[test]
    fn same_asset_config_disables_when_liability_bank_is_not_eligible() {
        let mint = Pubkey::new_unique();
        let oracle_key = Pubkey::new_unique();
        let mut shared_mint = None;
        let mut shared_oracle_key = None;
        let mut shared_feed_family = None;
        let mut shared_fixed_price = None;
        let mut lowest_liab_weight = None;
        let mut bank = same_asset_eligible_bank(mint, oracle_key, I80F48!(1.00));
        bank.update_flag(false, BANK_SAME_ASSET_EMODE_ELIGIBLE);

        assert!(!update_reconciled_same_asset_config(
            &mut shared_mint,
            &mut shared_oracle_key,
            &mut shared_feed_family,
            &mut shared_fixed_price,
            &mut lowest_liab_weight,
            &bank,
            bank.mint,
            I80F48!(1.00),
        ));
        assert_eq!(shared_mint, None);
        assert_eq!(lowest_liab_weight, None);
    }

    #[test]
    fn same_asset_config_uses_least_favorable_liability_weight() {
        let mint = Pubkey::new_unique();
        let oracle_key = Pubkey::new_unique();
        let mut shared_mint = None;
        let mut shared_oracle_key = None;
        let mut shared_feed_family = None;
        let mut shared_fixed_price = None;
        let mut lowest_liab_weight = None;
        let bank_a = same_asset_eligible_bank(mint, oracle_key, I80F48!(1.05));
        let bank_b = same_asset_eligible_bank(mint, oracle_key, I80F48!(1.00));

        assert!(update_reconciled_same_asset_config(
            &mut shared_mint,
            &mut shared_oracle_key,
            &mut shared_feed_family,
            &mut shared_fixed_price,
            &mut lowest_liab_weight,
            &bank_a,
            bank_a.mint,
            I80F48!(1.05),
        ));
        assert!(update_reconciled_same_asset_config(
            &mut shared_mint,
            &mut shared_oracle_key,
            &mut shared_feed_family,
            &mut shared_fixed_price,
            &mut lowest_liab_weight,
            &bank_b,
            bank_b.mint,
            I80F48!(1.00),
        ));

        assert_eq!(lowest_liab_weight, Some(I80F48!(1.00)));
        assert_eq!(
            compute_same_asset_emode_weight(I80F48::from_num(100), lowest_liab_weight.unwrap()),
            compute_same_asset_emode_weight(I80F48::from_num(100), I80F48!(1.00))
        );
    }

    #[test]
    fn same_asset_requirement_decoded_leverage_at_or_below_one_is_treated_as_disabled() {
        let group = MarginfiGroup {
            same_asset_emode_init_leverage: basis_to_u32(I80F48::ONE),
            same_asset_emode_maint_leverage: basis_to_u32(I80F48::ONE),
            ..Default::default()
        };

        assert_eq!(
            same_asset_leverage_for_requirement(RequirementType::Initial, &group),
            None
        );
        assert_eq!(
            same_asset_leverage_for_requirement(RequirementType::Maintenance, &group),
            None
        );
    }

    /// Verify the operation-kind checks clamp sub-threshold dust to zero so
    /// it can't leak shares onto the prohibited side.
    mod tolerance_clamping {
        use super::*;
        use bytemuck::Zeroable;
        use marginfi_type_crate::types::{Balance, Bank};

        const SHARES: i128 = 10;

        /// Build a bank/balance pair where the user holds `(asset_shares,
        /// liability_shares)` and the bank's totals carry a healthy buffer
        /// from other (fictional) participants. Deposit and borrow caps are
        /// disabled (`u64::MAX`) so the test isolates the operation-type
        /// invariant rather than tripping on a downstream limit.
        fn make_bank_and_balance(
            asset_share_value: I80F48,
            liability_share_value: I80F48,
            asset_shares: I80F48,
            liability_shares: I80F48,
        ) -> (Bank, Balance) {
            let mut bank = Bank::zeroed();
            bank.asset_share_value = asset_share_value.into();
            bank.liability_share_value = liability_share_value.into();
            // Buffer the totals so utilization stays healthy after the call
            // and so dust on the prohibited side, if leaked, doesn't fail the
            // utilization-ratio check.
            let buffer = I80F48::from_num(1_000);
            bank.total_asset_shares = (asset_shares + buffer).into();
            bank.total_liability_shares = liability_shares.into();
            bank.config.deposit_limit = u64::MAX;
            bank.config.borrow_limit = u64::MAX;

            let mut balance = Balance::zeroed();
            balance.active = 1;
            balance.asset_shares = asset_shares.into();
            balance.liability_shares = liability_shares.into();
            (bank, balance)
        }

        #[test]
        fn liquidation_credit_clears_order_tag_on_full_repay_and_flip() {
            for credit in [I80F48!(10), I80F48!(15)] {
                let (mut bank, mut balance) =
                    make_bank_and_balance(I80F48::ONE, I80F48::ONE, I80F48::ZERO, I80F48!(10));
                balance.tag = 17;
                let mut wrapper = BankAccountWrapper {
                    balance: &mut balance,
                    bank: &mut bank,
                };
                // This is the liquidator's seized-collateral credit, which can repay or flip debt.
                wrapper.deposit_ignore_deposit_cap(I80F48!(4)).unwrap();
                assert_eq!(wrapper.balance.tag, 17);
                wrapper
                    .deposit_ignore_deposit_cap(credit - I80F48!(4))
                    .unwrap();
                assert_eq!(wrapper.balance.tag, 0);
                assert_eq!(
                    wrapper.balance.get_side(),
                    if credit == I80F48!(10) {
                        None
                    } else {
                        Some(BalanceSide::Assets)
                    }
                );
                assert!(wrapper.balance.is_active());
            }
        }

        #[test]
        fn withdrawal_clears_order_tag_on_empty_and_liquidation_flip() {
            for amount in [I80F48!(10), I80F48!(15)] {
                let (mut bank, mut balance) =
                    make_bank_and_balance(I80F48::ONE, I80F48::ONE, I80F48!(10), I80F48::ZERO);
                balance.tag = 23;
                let mut wrapper = BankAccountWrapper {
                    balance: &mut balance,
                    bank: &mut bank,
                };
                wrapper.withdraw(I80F48!(4)).unwrap();
                assert_eq!(wrapper.balance.tag, 23);
                // Ordinary withdrawal can empty a slot; liquidation can also flip its side.
                if amount == I80F48!(10) {
                    wrapper.withdraw(I80F48!(6)).unwrap();
                } else {
                    wrapper.withdraw_ignore_borrow_cap(I80F48!(11)).unwrap();
                }
                assert_eq!(wrapper.balance.tag, 0);
                assert_eq!(
                    wrapper.balance.get_side(),
                    if amount == I80F48!(10) {
                        None
                    } else {
                        Some(BalanceSide::Liabilities)
                    }
                );
                assert!(wrapper.balance.is_active());
            }
        }

        #[test]
        fn shared_repay_clears_tag_before_balance_is_borrowed_again() {
            let (mut bank, mut balance) =
                make_bank_and_balance(I80F48::ONE, I80F48::ONE, I80F48::ZERO, I80F48!(10));
            balance.tag = 42;
            let mut wrapper = BankAccountWrapper {
                balance: &mut balance,
                bank: &mut bank,
            };
            wrapper.repay(I80F48!(4)).unwrap();
            assert_eq!(wrapper.balance.tag, 42);
            wrapper.repay(I80F48!(6)).unwrap();
            assert_eq!(wrapper.balance.get_side(), None);
            assert_eq!(wrapper.balance.tag, 0);
            wrapper.borrow(I80F48!(10)).unwrap();
            assert_eq!(wrapper.balance.get_side(), Some(BalanceSide::Liabilities));
            assert_eq!(wrapper.balance.tag, 0);
        }

        #[test]
        fn withdrawal_clears_tag_when_remaining_shares_are_below_empty_threshold() {
            let (mut bank, mut balance) =
                make_bank_and_balance(I80F48::ONE, I80F48::ONE, I80F48!(10), I80F48::ZERO);
            balance.tag = 9;
            let mut wrapper = BankAccountWrapper {
                balance: &mut balance,
                bank: &mut bank,
            };
            wrapper.withdraw(I80F48!(9.5)).unwrap();
            assert_eq!(I80F48::from(wrapper.balance.asset_shares), I80F48!(0.5));
            assert_eq!(wrapper.balance.get_side(), None);
            assert_eq!(wrapper.balance.tag, 0);
        }

        /// `withdraw` on a bank with fractional `asset_share_value`. Choose an
        /// integer `amount` slightly above `current_asset_amount` so that
        /// `liability_amount_increase = amount - current_asset_amount` falls
        /// inside `(0, ZERO_AMOUNT_THRESHOLD)`. With the bug, this mints
        /// liability shares on a `WithdrawOnly` path.
        #[test]
        fn withdraw_only_does_not_mint_dust_liability() {
            // share_value < 1 by 5e-6 → current_asset_amount = 10 * 0.999995 = 9.99995.
            let asset_share_value = I80F48!(0.999995);
            let asset_shares = I80F48::from_num(SHARES);
            let (mut bank, mut balance) =
                make_bank_and_balance(asset_share_value, I80F48::ONE, asset_shares, I80F48::ZERO);
            let current_asset_amount = asset_shares * asset_share_value;
            // Withdraw exactly SHARES raw units → liability_amount_increase = 5e-5,
            // which is < ZERO_AMOUNT_THRESHOLD (1e-4) and bypasses the check.
            let withdraw_amount = I80F48::from_num(SHARES);
            let dust = withdraw_amount - current_asset_amount;
            assert!(dust > I80F48::ZERO && dust < ZERO_AMOUNT_THRESHOLD);
            let bank_total_liability_shares_before = I80F48::from(bank.total_liability_shares);

            let mut wrapper = BankAccountWrapper {
                balance: &mut balance,
                bank: &mut bank,
            };
            wrapper.withdraw(withdraw_amount).unwrap();

            // With the fix, the prohibited liability side stays at zero — no
            // dust is booked into shares on a `WithdrawOnly` path.
            assert_eq!(
                I80F48::from(balance.liability_shares),
                I80F48::ZERO,
                "WithdrawOnly leaked a dust liability into balance.liability_shares"
            );
            assert_eq!(
                I80F48::from(bank.total_liability_shares),
                bank_total_liability_shares_before,
                "WithdrawOnly leaked dust into bank.total_liability_shares"
            );
        }

        #[test]
        fn withdraw_rejects_positive_amount_with_zero_asset_shares_burned() {
            let asset_share_value = I80F48::from_num((1u64 << 48) + 1);
            let (mut bank, mut balance) =
                make_bank_and_balance(asset_share_value, I80F48::ONE, I80F48::ONE, I80F48::ZERO);

            let mut wrapper = BankAccountWrapper {
                balance: &mut balance,
                bank: &mut bank,
            };

            let err = wrapper.withdraw(I80F48::ONE).unwrap_err();
            assert_eq!(err, MarginfiError::IllegalBalanceState.into());
        }

        /// `repay` on a bank with fractional `liability_share_value`. Choose
        /// `amount` slightly above the user's `current_liability_amount` so
        /// that `asset_amount_increase = amount - current_liability_amount`
        /// falls inside `(0, ZERO_AMOUNT_THRESHOLD)`. With the bug, this mints
        /// asset shares on a `RepayOnly` path.
        #[test]
        fn repay_only_does_not_mint_dust_asset() {
            let liability_share_value = I80F48!(0.999995);
            let liability_shares = I80F48::from_num(SHARES);
            let (mut bank, mut balance) = make_bank_and_balance(
                I80F48::ONE,
                liability_share_value,
                I80F48::ZERO,
                liability_shares,
            );
            let current_liability_amount = liability_shares * liability_share_value;
            let repay_amount = I80F48::from_num(SHARES);
            let dust = repay_amount - current_liability_amount;
            assert!(dust > I80F48::ZERO && dust < ZERO_AMOUNT_THRESHOLD);
            let bank_total_asset_shares_before = I80F48::from(bank.total_asset_shares);

            let mut wrapper = BankAccountWrapper {
                balance: &mut balance,
                bank: &mut bank,
            };
            wrapper.repay(repay_amount).unwrap();

            assert_eq!(
                I80F48::from(balance.asset_shares),
                I80F48::ZERO,
                "RepayOnly leaked a dust asset into balance.asset_shares"
            );
            assert_eq!(
                I80F48::from(bank.total_asset_shares),
                bank_total_asset_shares_before,
                "RepayOnly leaked dust into bank.total_asset_shares"
            );
        }

        /// Sanity: a delta above the tolerance still errors with
        /// `OperationWithdrawOnly` (the guard is preserved by the fix).
        #[test]
        fn withdraw_only_still_rejects_above_threshold() {
            let (mut bank, mut balance) = make_bank_and_balance(
                I80F48!(0.9),
                I80F48::ONE,
                I80F48::from_num(SHARES),
                I80F48::ZERO,
            );
            let mut wrapper = BankAccountWrapper {
                balance: &mut balance,
                bank: &mut bank,
            };
            let err = wrapper.withdraw(I80F48::from_num(SHARES)).unwrap_err();
            assert_eq!(err, MarginfiError::OperationWithdrawOnly.into());
        }

        /// `DepositOnly` clamp on the opposite (liability) side. A balance
        /// carries sub-threshold leftover liability shares; without the clamp
        /// a depositor would silently retire that dust.
        #[test]
        fn deposit_only_does_not_consume_dust_liability() {
            let liability_shares = I80F48!(0.00005);
            let (mut bank, mut balance) =
                make_bank_and_balance(I80F48::ONE, I80F48::ONE, I80F48::ZERO, liability_shares);
            let bank_total_liability_shares_before = I80F48::from(bank.total_liability_shares);

            let mut wrapper = BankAccountWrapper {
                balance: &mut balance,
                bank: &mut bank,
            };
            wrapper.deposit(I80F48::from_num(SHARES)).unwrap();

            assert_eq!(
                I80F48::from(balance.liability_shares),
                liability_shares,
                "DepositOnly consumed dust from balance.liability_shares"
            );
            assert_eq!(
                I80F48::from(bank.total_liability_shares),
                bank_total_liability_shares_before,
                "DepositOnly consumed dust from bank.total_liability_shares"
            );
        }

        /// `BorrowOnly` clamp on the opposite (asset) side. Mirror of the
        /// DepositOnly case — sub-threshold leftover asset shares must not
        /// be silently forfeited by a borrow.
        #[test]
        fn borrow_only_does_not_consume_dust_asset() {
            let asset_shares = I80F48!(0.00005);
            let (mut bank, mut balance) =
                make_bank_and_balance(I80F48::ONE, I80F48::ONE, asset_shares, I80F48::ZERO);
            let bank_total_asset_shares_before = I80F48::from(bank.total_asset_shares);

            let mut wrapper = BankAccountWrapper {
                balance: &mut balance,
                bank: &mut bank,
            };
            wrapper.borrow(I80F48::from_num(SHARES)).unwrap();

            assert_eq!(
                I80F48::from(balance.asset_shares),
                asset_shares,
                "BorrowOnly consumed dust from balance.asset_shares"
            );
            assert_eq!(
                I80F48::from(bank.total_asset_shares),
                bank_total_asset_shares_before,
                "BorrowOnly consumed dust from bank.total_asset_shares"
            );
        }
    }

    /// Verify `close_balance` decrements bank totals + position counters and
    /// routes asset-side residual to `collected_insurance_fees_outstanding`.
    mod close_balance_accounting {
        use super::*;
        use bytemuck::Zeroable;
        use marginfi_type_crate::types::{Balance, Bank};

        const BUFFER: i128 = 1_000;

        fn make_bank_and_balance(
            asset_share_value: I80F48,
            liability_share_value: I80F48,
            balance_asset_shares: I80F48,
            balance_liability_shares: I80F48,
            initial_lending_count: i32,
            initial_borrowing_count: i32,
        ) -> (Bank, Balance) {
            let mut bank = Bank::zeroed();
            bank.asset_share_value = asset_share_value.into();
            bank.liability_share_value = liability_share_value.into();
            // Bank holds the user's shares plus an external buffer so totals
            // stay positive after dust removal.
            let buffer = I80F48::from_num(BUFFER);
            bank.total_asset_shares = (balance_asset_shares + buffer).into();
            bank.total_liability_shares = balance_liability_shares.into();
            bank.config.deposit_limit = u64::MAX;
            bank.config.borrow_limit = u64::MAX;
            bank.lending_position_count = initial_lending_count;
            bank.borrowing_position_count = initial_borrowing_count;

            let mut balance = Balance::zeroed();
            balance.active = 1;
            balance.asset_shares = balance_asset_shares.into();
            balance.liability_shares = balance_liability_shares.into();
            (bank, balance)
        }

        /// Dust shares (`shares < ZERO_AMOUNT_THRESHOLD`) — represents a
        /// position that already crossed below threshold via a prior
        /// withdraw/repay, so the counter was decremented earlier. Closing
        /// must NOT decrement again, but must still unwind the dust from
        /// `bank.total_asset_shares` and route the dust amount to
        /// `collected_insurance_fees_outstanding`.
        #[test]
        fn asset_dust_unwinds_totals_and_routes_to_insurance_fees() {
            let asset_share_value = I80F48::ONE;
            let dust_shares = I80F48!(0.00005);
            let (mut bank, mut balance) = make_bank_and_balance(
                asset_share_value,
                I80F48::ONE,
                dust_shares,
                I80F48::ZERO,
                /* lending_count */ 5,
                /* borrowing_count */ 0,
            );
            let expected_dust_amount = dust_shares * asset_share_value;
            let total_asset_shares_before = I80F48::from(bank.total_asset_shares);
            let insurance_fees_before = I80F48::from(bank.collected_insurance_fees_outstanding);

            let mut wrapper = BankAccountWrapper {
                balance: &mut balance,
                bank: &mut bank,
            };
            wrapper.close_balance(false).unwrap();

            assert_eq!(balance.active, 0, "balance slot not freed");
            assert_eq!(
                I80F48::from(bank.total_asset_shares),
                total_asset_shares_before - dust_shares,
                "bank.total_asset_shares not decremented by dust"
            );
            assert_eq!(
                I80F48::from(bank.collected_insurance_fees_outstanding),
                insurance_fees_before + expected_dust_amount,
                "asset dust not routed to insurance fees"
            );
            // Counter was NOT incremented for this slot (shares < threshold),
            // so closing must NOT decrement it.
            assert_eq!(
                bank.lending_position_count, 5,
                "lending_position_count incorrectly decremented for sub-threshold shares"
            );
        }

        /// Liability-side dust — analogous to asset case, but no insurance-fees
        /// routing: the borrower kept the dust tokens (bad debt), and removing
        /// the phantom shares makes that loss explicit instead of leaving it
        /// to compound forever.
        #[test]
        fn liability_dust_unwinds_totals() {
            let (mut bank, mut balance) = make_bank_and_balance(
                I80F48::ONE,
                I80F48::ONE,
                I80F48::ZERO,
                I80F48!(0.00005),
                /* lending_count */ 0,
                /* borrowing_count */ 3,
            );
            let total_liability_shares_before = I80F48::from(bank.total_liability_shares);
            let insurance_fees_before = I80F48::from(bank.collected_insurance_fees_outstanding);

            let mut wrapper = BankAccountWrapper {
                balance: &mut balance,
                bank: &mut bank,
            };
            wrapper.close_balance(false).unwrap();

            assert_eq!(
                I80F48::from(bank.total_liability_shares),
                total_liability_shares_before - I80F48!(0.00005),
                "bank.total_liability_shares not decremented by dust"
            );
            assert_eq!(
                I80F48::from(bank.collected_insurance_fees_outstanding),
                insurance_fees_before,
                "liability dust should not affect insurance fees"
            );
            assert_eq!(
                bank.borrowing_position_count, 3,
                "borrowing_position_count incorrectly decremented for sub-threshold shares"
            );
        }

        /// Counter-leak case: shares are ABOVE `ZERO_AMOUNT_THRESHOLD` but
        /// the corresponding amount is BELOW it because `share_value` has
        /// collapsed (e.g. after bad-debt socialization on the asset side).
        /// The check on `current_amount` passes, so `close_balance` is
        /// callable, and the position counter must be decremented here —
        /// no prior op ever crossed it downward.
        #[test]
        fn collapsed_share_value_decrements_position_counter() {
            // share_value tiny → amount = 0.01 * 0.001 = 1e-5 < threshold,
            // but shares = 0.01 > threshold.
            let asset_share_value = I80F48!(0.001);
            let asset_shares = I80F48!(0.01);
            let (mut bank, mut balance) = make_bank_and_balance(
                asset_share_value,
                I80F48::ONE,
                asset_shares,
                I80F48::ZERO,
                /* lending_count */ 1,
                /* borrowing_count */ 0,
            );
            assert!(asset_shares.is_positive_with_tolerance(ZERO_AMOUNT_THRESHOLD));
            let current_asset_amount = asset_shares * asset_share_value;
            assert!(current_asset_amount.is_zero_with_tolerance(ZERO_AMOUNT_THRESHOLD));

            let mut wrapper = BankAccountWrapper {
                balance: &mut balance,
                bank: &mut bank,
            };
            wrapper.close_balance(false).unwrap();

            assert_eq!(
                bank.lending_position_count, 0,
                "lending_position_count not decremented for above-threshold shares"
            );
        }

        #[test]
        fn repay_all_unwinds_opposite_asset_dust() {
            let asset_dust = I80F48!(0.00005);
            let liability_shares = I80F48::from_num(10);
            let (mut bank, mut balance) = make_bank_and_balance(
                I80F48::ONE,
                I80F48::ONE,
                asset_dust,
                liability_shares,
                /* lending_count */ 0,
                /* borrowing_count */ 1,
            );
            let total_asset_shares_before = I80F48::from(bank.total_asset_shares);
            let total_liability_shares_before = I80F48::from(bank.total_liability_shares);
            let insurance_fees_before = I80F48::from(bank.collected_insurance_fees_outstanding);

            let mut wrapper = BankAccountWrapper {
                balance: &mut balance,
                bank: &mut bank,
            };
            wrapper.repay_all(false, true).unwrap();

            assert_eq!(balance.active, 0, "balance slot not freed");
            assert_eq!(
                I80F48::from(bank.total_asset_shares),
                total_asset_shares_before - asset_dust,
                "repay_all left asset dust in bank.total_asset_shares"
            );
            assert_eq!(
                I80F48::from(bank.total_liability_shares),
                total_liability_shares_before - liability_shares,
                "repay_all did not remove liability shares"
            );
            assert_eq!(
                I80F48::from(bank.collected_insurance_fees_outstanding),
                insurance_fees_before + asset_dust,
                "repay_all did not route closed asset dust to insurance fees"
            );
            assert_eq!(
                bank.lending_position_count, 0,
                "lending_position_count incorrectly decremented for sub-threshold asset dust"
            );
            assert_eq!(
                bank.borrowing_position_count, 0,
                "borrowing_position_count not decremented for closed liability"
            );
        }

        #[test]
        fn withdraw_all_unwinds_opposite_liability_dust() {
            let asset_shares = I80F48::from_num(10);
            let liability_dust = I80F48!(0.00005);
            let (mut bank, mut balance) = make_bank_and_balance(
                I80F48::ONE,
                I80F48::ONE,
                asset_shares,
                liability_dust,
                /* lending_count */ 1,
                /* borrowing_count */ 0,
            );
            let total_asset_shares_before = I80F48::from(bank.total_asset_shares);
            let total_liability_shares_before = I80F48::from(bank.total_liability_shares);
            let insurance_fees_before = I80F48::from(bank.collected_insurance_fees_outstanding);

            let mut wrapper = BankAccountWrapper {
                balance: &mut balance,
                bank: &mut bank,
            };
            wrapper.withdraw_all(false).unwrap();

            assert_eq!(balance.active, 0, "balance slot not freed");
            assert_eq!(
                I80F48::from(bank.total_asset_shares),
                total_asset_shares_before - asset_shares,
                "withdraw_all did not remove asset shares"
            );
            assert_eq!(
                I80F48::from(bank.total_liability_shares),
                total_liability_shares_before - liability_dust,
                "withdraw_all left liability dust in bank.total_liability_shares"
            );
            assert_eq!(
                I80F48::from(bank.collected_insurance_fees_outstanding),
                insurance_fees_before,
                "withdraw_all should not route liability dust to insurance fees"
            );
            assert_eq!(
                bank.lending_position_count, 0,
                "lending_position_count not decremented for closed asset"
            );
            assert_eq!(
                bank.borrowing_position_count, 0,
                "borrowing_position_count incorrectly decremented for sub-threshold liability dust"
            );
        }
    }
}
