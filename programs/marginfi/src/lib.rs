#![allow(clippy::diverging_sub_expression, clippy::too_many_arguments)]

pub mod allocator;
pub mod constants;
pub mod errors;
pub mod events;
pub mod instructions;
pub mod ix_utils;
pub mod macros;
pub mod prelude;
pub mod state;
pub mod utils;

use anchor_lang::prelude::*;
use instructions::*;
use marginfi_type_crate::types::{
    BankConfigCompact, BankConfigFast, BankConfigGov, EmodeEntry, InterestRateConfigOpt,
    InterestTriggerConfig, OrderTrigger, RebalanceMove, WrappedI80F48, MAX_EMODE_ENTRIES,
};
use prelude::*;

pub use id_crate::ID;

#[program]
pub mod marginfi {
    use super::*;

    /// (admin only) Initialize a new marginfi group. The signer becomes the group admin.
    pub fn marginfi_group_initialize(ctx: Context<MarginfiGroupInitialize>) -> MarginfiResult {
        marginfi_group::initialize_group(ctx)
    }

    /// Configure fast-admin group roles. `None` leaves a field unchanged.
    ///
    /// Note: `new_emissions_admin` is deprecated and currently has no on-chain effect.
    pub fn marginfi_group_configure(
        ctx: Context<MarginfiGroupConfigure>,
        new_admin: Option<Pubkey>,
        new_curve_admin: Option<Pubkey>,
        new_limit_admin: Option<Pubkey>,
        new_flow_admin: Option<Pubkey>,
        new_emissions_admin: Option<Pubkey>,
        new_metadata_admin: Option<Pubkey>,
    ) -> MarginfiResult {
        marginfi_group::configure(
            ctx,
            new_admin,
            new_curve_admin,
            new_limit_admin,
            new_flow_admin,
            new_emissions_admin,
            new_metadata_admin,
        )
    }

    /// Configure slow, timelocked governance group roles, the fast admin, and e-mode leverage
    /// caps. `None` leaves a field unchanged.
    /// Same-asset emode leverage is disabled by configuring both init and maint leverage to `1`;
    /// values below `1`, including `0`, are invalid.
    pub fn marginfi_group_configure_gov(
        ctx: Context<MarginfiGroupConfigureGov>,
        new_admin: Option<Pubkey>,
        new_emode_admin: Option<Pubkey>,
        new_risk_admin: Option<Pubkey>,
        emode_max_init_leverage: Option<WrappedI80F48>,
        emode_max_maint_leverage: Option<WrappedI80F48>,
        same_asset_emode_init_leverage: Option<WrappedI80F48>,
        same_asset_emode_maint_leverage: Option<WrappedI80F48>,
    ) -> MarginfiResult {
        marginfi_group::configure_gov(
            ctx,
            new_admin,
            new_emode_admin,
            new_risk_admin,
            emode_max_init_leverage,
            emode_max_maint_leverage,
            same_asset_emode_init_leverage,
            same_asset_emode_maint_leverage,
        )
    }

    /// Bootstrap or rotate the slow governance admin. When the stored value is zero on a resized
    /// legacy group, the fast admin may bootstrap it once; thereafter only the current governance
    /// admin may rotate it.
    pub fn marginfi_group_set_governance_admin(
        ctx: Context<SetGovernanceAdmin>,
        new_governance_admin: Pubkey,
    ) -> MarginfiResult {
        marginfi_group::set_governance_admin(ctx, new_governance_admin)
    }

    /// (governance_admin only) Add a new bank to the lending pool
    pub fn lending_pool_add_bank(
        ctx: Context<LendingPoolAddBank>,
        bank_config: BankConfigCompact,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_add_bank(ctx, bank_config)
    }

    /// (governance_admin only) A copy of lending_pool_add_bank with an additional bank seed.
    /// This seed is used to create a PDA for the bank's signature.
    /// lending_pool_add_bank is preserved for backwards compatibility.
    pub fn lending_pool_add_bank_with_seed(
        ctx: Context<LendingPoolAddBankWithSeed>,
        bank_config: BankConfigCompact,
        bank_seed: u64,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_add_bank_with_seed(ctx, bank_config, bank_seed)
    }

    /// (governance_admin only) Staging or localnet only, panics on mainnet
    /// This instruction is used to clone a bank to a new PDA.
    pub fn lending_pool_clone_bank(
        ctx: Context<LendingPoolCloneBank>,
        bank_seed: u64,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_clone_bank(ctx, bank_seed)
    }

    /// (permissionless) Add a staked collateral bank. Requires a valid SPL single-pool LST mint.
    pub fn lending_pool_add_bank_permissionless(
        ctx: Context<LendingPoolAddBankPermissionless>,
        bank_seed: u64,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_add_bank_permissionless(ctx, bank_seed)
    }

    /// (permissionless) Backfill `IS_T22` on existing banks created before this flag existed.
    /// Also optionally backfills `bank_seed` in the same call.
    /// Pass `None` to skip seed backfill, `Some(seed)` to backfill (including `Some(0)`).
    pub fn lending_pool_backfill_bank_is_t22_flag(
        ctx: Context<LendingPoolBackfillBankIsT22Flag>,
        bank_seed: Option<u64>,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_backfill_bank_is_t22_flag(ctx, bank_seed)
    }

    /// (permissionless) Backfill validator vote account on existing staked-collateral banks.
    /// No-op if already set to the same validator vote account.
    pub fn lending_pool_backfill_staked_bank_validator_vote_account(
        ctx: Context<LendingPoolBackfillStakedBankValidatorVoteAccount>,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_backfill_staked_bank_validator_vote_account(ctx)
    }

    /// (slow governance_admin only) Disable stake pricing, i.e. effectively forbidding all operations
    /// involving stake banks.
    /// To be used during the rollout of the SVSP upgrade.
    /// To be removed once SVSP update is rolled out (likely in 1.10)
    pub fn disable_staked_oracles(ctx: Context<DisableStakedOracles>) -> MarginfiResult {
        marginfi_group::disable_staked_oracles(ctx)
    }

    /// (slow governance_admin only) Enable SPL single-pool on-ramp lamports in staked-collateral oracle
    /// pricing.
    /// To be removed once SVSP update is rolled out (likely in 1.10)
    /// This flips a per-group config flag so that every staked oracle uses the canonical single-pool NAV
    /// formula.
    pub fn enable_staked_oracle_onramp(ctx: Context<EnableStakedOracleOnramp>) -> MarginfiResult {
        marginfi_group::enable_staked_oracle_onramp(ctx)
    }

    /// Configure fast-admin bank parameters. Operational banks may be paused, set to
    /// ReduceOnly, or set to ReduceOnlyWithBorrowingPower; the latter may subsequently be set to
    /// ReduceOnly. The fast admin may pause a bank from any state. Restoring a bank to
    /// Operational requires `lending_pool_configure_bank_gov`.
    pub fn lending_pool_configure_bank(
        ctx: Context<LendingPoolConfigureBank>,
        bank_config_opt: BankConfigFast,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_configure_bank(ctx, bank_config_opt)
    }

    /// Configure slow, timelocked governance bank parameters, including risk settings,
    /// freezing bank settings, and restoring a bank to Operational.
    pub fn lending_pool_configure_bank_gov(
        ctx: Context<LendingPoolConfigureBankGov>,
        bank_config_opt: BankConfigGov,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_configure_bank_gov(ctx, bank_config_opt)
    }

    /// (delegate_curve_admin only) Update interest rate config. Does nothing if bank has
    /// `FREEZE_SETTINGS`.
    pub fn lending_pool_configure_bank_interest_only(
        ctx: Context<LendingPoolConfigureBankInterestOnly>,
        interest_rate_config: InterestRateConfigOpt,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_configure_bank_interest_only(ctx, interest_rate_config)
    }

    /// (delegate_limit_admin only) Update deposit/borrow/init limits only.
    pub fn lending_pool_configure_bank_limits_only(
        ctx: Context<LendingPoolConfigureBankLimitsOnly>,
        deposit_limit: Option<u64>,
        borrow_limit: Option<u64>,
        total_asset_value_init_limit: Option<u64>,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_configure_bank_limits_only(
            ctx,
            deposit_limit,
            borrow_limit,
            total_asset_value_init_limit,
        )
    }

    /// (risk_admin only) - Signals all of a bank's liability have been deleveraged. Used if a bank
    /// still has liability dust after the risk admin has completed deleveraging all debts. The
    /// risk admin is trusted not to execute this until all non-dust debts have been deleveraged.
    pub fn lending_pool_force_tokenless_repay_complete(
        ctx: Context<LendingPoolForceTokenlessRepayComplete>,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_force_tokenless_repay_complete(ctx)
    }

    /// (admin or risk_admin) Clear an active circuit-breaker halt on a bank.
    /// * `reseed_reference` - If true, also zero the EMA reference so the next pulse reseeds it
    ///   from live oracle data (use when clearing because the new price level is valid and the
    ///   pre-halt reference would cause an immediate re-halt).
    pub fn lending_pool_clear_circuit_breaker(
        ctx: Context<LendingPoolClearCircuitBreaker>,
        reseed_reference: bool,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_clear_circuit_breaker(ctx, reseed_reference)
    }

    /// (governance_admin only)
    pub fn lending_pool_configure_bank_oracle(
        ctx: Context<LendingPoolConfigureBankOracle>,
        setup: u8,
        oracle: Pubkey,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_configure_bank_oracle(ctx, setup, oracle)
    }

    /// (governance_admin only) Point a bank at a Scope feed entry. Picks `Scope`, `ScopeKamino`, or
    /// `ScopeJuplend` from the bank's asset tag; Kamino/JupLend banks pass their reserve/lending
    /// account after the feed in remaining accounts.
    /// * oracle - the feed's `OraclePrices` account
    /// * entry_index - which of the 512 entries in that account prices this bank
    pub fn lending_pool_configure_bank_oracle_scope(
        ctx: Context<LendingPoolConfigureBankOracle>,
        oracle: Pubkey,
        entry_index: u16,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_configure_bank_oracle_scope(ctx, oracle, entry_index)
    }

    /// (governance_admin only)
    pub fn lending_pool_set_oracle_price(
        ctx: Context<LendingPoolSetOraclePrice>,
        price: WrappedI80F48,
        setup: u8,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_set_oracle_price(ctx, price, setup)
    }

    /// (governance_admin only) Initialize the per-group same-asset e-mode registry.
    pub fn lending_pool_init_same_asset_emode_registry(
        ctx: Context<LendingPoolInitSameAssetEmodeRegistry>,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_init_same_asset_emode_registry(ctx)
    }

    /// (governance_admin only) Opt a bank in/out of same-asset e-mode participation.
    pub fn lending_pool_set_bank_same_asset_emode_eligibility(
        ctx: Context<LendingPoolSetBankSameAssetEmodeEligibility>,
        enabled: bool,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_set_bank_same_asset_emode_eligibility(ctx, enabled)
    }

    /// (governance_admin only)
    pub fn lending_pool_configure_bank_emode(
        ctx: Context<LendingPoolConfigureBankEmode>,
        emode_tag: u16,
        entries: [EmodeEntry; MAX_EMODE_ENTRIES],
    ) -> MarginfiResult {
        marginfi_group::lending_pool_configure_bank_emode(ctx, emode_tag, entries)
    }

    /// (governance_admin only) Copies emode settings from one bank to another. Useful when applying
    /// emode settings from e.g. one LST to another.
    pub fn lending_pool_clone_emode(ctx: Context<LendingPoolCloneEmode>) -> MarginfiResult {
        marginfi_group::lending_pool_clone_emode(ctx)
    }

    /// (snapshot manager only) Initialize the monitor snapshot archive account metadata.
    pub fn monitor_archive_initialize(
        ctx: Context<MonitorArchiveInitialize>,
        snapshot_manager: Pubkey,
    ) -> MarginfiResult {
        marginfi_group::monitor_archive_initialize(ctx, snapshot_manager)
    }

    /// (snapshot manager only) Upsert a batch of monitor snapshots into the archive account.
    ///
    /// Mints are sourced positionally from `remaining_accounts`: `updates[i]` maps to
    /// `remaining_accounts[i]`.
    pub fn monitor_archive_upsert_batch(
        ctx: Context<MonitorArchiveUpsertBatch>,
        updates: Vec<SnapshotUpdateInput>,
    ) -> MarginfiResult {
        marginfi_group::monitor_archive_upsert_batch(ctx, updates)
    }

    /// (fast group admin only) Set one pair of the group's variable-borrow premium matrix:
    /// `rate > 0` inserts or updates the pair, `rate == 0` removes it.
    pub fn lending_pool_configure_group_premium(
        ctx: Context<LendingPoolConfigureGroupPremium>,
        collateral_tag: u16,
        liability_tag: u16,
        rate: u32,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_configure_group_premium(
            ctx,
            collateral_tag,
            liability_tag,
            rate,
        )
    }

    /// (fast group admin only) Set a bank's premium tag and toggle premium accrual for its borrowers.
    pub fn lending_pool_configure_bank_premium(
        ctx: Context<LendingPoolConfigureBankPremium>,
        premium_tag: u16,
        active: bool,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_configure_bank_premium(ctx, premium_tag, active)
    }

    /// (permissionless) Deposit same-bank emissions directly into liquidity vault and increase
    /// depositors' value via `asset_share_value`.
    pub fn lending_pool_emissions_deposit(
        ctx: Context<LendingPoolEmissionsDeposit>,
        amount: u64,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_emissions_deposit(ctx, amount)
    }

    /// (risk_admin or admin, unless `PERMISSIONLESS_BAD_DEBT_SETTLEMENT_FLAG` is set on the bank)
    /// Handle bad debt of a bankrupt marginfi account for a given bank. Covers bad debt from the
    /// insurance fund and socializes any remainder among depositors.
    pub fn lending_pool_handle_bankruptcy<'info>(
        ctx: Context<'info, LendingPoolHandleBankruptcy<'info>>,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_handle_bankruptcy(ctx)
    }

    /// (primary admin only) Withdraw directly from a bank liquidity vault and lower
    /// `asset_share_value` proportionally. No marginfi account is involved.
    pub fn super_admin_withdraw<'info>(
        ctx: Context<'info, SuperAdminWithdraw<'info>>,
        amount: u64,
    ) -> MarginfiResult {
        marginfi_group::super_admin_withdraw(ctx, amount)
    }

    /// (primary admin only) Deposit directly into a bank liquidity vault and raise
    /// `asset_share_value` proportionally. No marginfi account is involved.
    pub fn super_admin_deposit<'info>(
        ctx: Context<'info, SuperAdminDeposit<'info>>,
        amount: u64,
    ) -> MarginfiResult {
        marginfi_group::super_admin_deposit(ctx, amount)
    }

    // User instructions

    /// Initialize a marginfi account for a given group. The account is a fresh keypair, and must
    /// sign. If you are a CPI caller, consider using `marginfi_account_initialize_pda` instead, or
    /// create the account manually and use `transfer_to_new_account` to gift it to the owner you
    /// wish.
    pub fn marginfi_account_initialize(ctx: Context<MarginfiAccountInitialize>) -> MarginfiResult {
        marginfi_account::initialize_account(ctx)
    }

    /// (permissionless) Initialize a liquidation record PDA for a marginfi account. The fee_payer
    /// pays rent; the record is required for receivership liquidation.
    pub fn marginfi_account_init_liq_record(ctx: Context<InitLiquidationRecord>) -> MarginfiResult {
        marginfi_account::initialize_liquidation_record(ctx)
    }

    /// (permissionless) Close a liquidation record PDA and return rent to the original payer.
    /// Rent always goes to `record_payer`. Fails if the account is in receivership or deleverage.
    pub fn marginfi_account_close_liq_record(
        ctx: Context<CloseLiquidationRecord>,
    ) -> MarginfiResult {
        marginfi_account::close_liquidation_record(ctx)
    }

    /// (permissionless) Tag an unhealthy account, growing the allowed liquidation premium over
    /// time. Calling it on an account that is healthy again clears its existing tag.
    pub fn marginfi_account_tag_liq_record<'info>(
        ctx: Context<'info, TagLiquidationRecord<'info>>,
    ) -> MarginfiResult {
        marginfi_account::tag_liquidation_record(ctx)
    }

    /// The same as `marginfi_account_initialize`, except the created marginfi account uses a PDA
    /// (Program Derived Address)
    ///
    /// seeds:
    /// - marginfi_group
    /// - authority: The account authority (owner)  
    /// - account_index: A u16 value to allow multiple accounts per authority
    /// - third_party_id: Optional u16 for third-party tagging. Seeds < PDA_FREE_THRESHOLD can be
    ///   used freely. For a dedicated seed used by just your program (via CPI), contact us.
    pub fn marginfi_account_initialize_pda(
        ctx: Context<MarginfiAccountInitializePda>,
        account_index: u16,
        third_party_id: Option<u16>,
    ) -> MarginfiResult {
        marginfi_account::initialize_account_pda(ctx, account_index, third_party_id)
    }

    /// (user) Create a new Order.
    /// * bank_keys - Currently only two keys: the lending position and borrowing position in the
    ///   users's Balances for which the order is being placed
    /// * trigger - the type of order (stop loss, take profit, or both), and the threshold at which
    ///   to trigger the order, in dollars
    pub fn marginfi_account_place_order(
        ctx: Context<PlaceOrder>,
        bank_keys: Vec<Pubkey>,
        trigger: OrderTrigger,
    ) -> MarginfiResult {
        marginfi_account::place_order(ctx, bank_keys, trigger)
    }

    /// (user) Place an order that also unwinds the pair when its carry turns negative. The rates
    /// are measured from the banks' own reading history, so the order is live from placement.
    /// * interest - the carry-exit policy; `None` fields take the `INTEREST_DEFAULT_*` constants
    pub fn marginfi_account_place_interest_order(
        ctx: Context<PlaceOrder>,
        bank_keys: Vec<Pubkey>,
        trigger: OrderTrigger,
        interest: InterestTriggerConfig,
    ) -> MarginfiResult {
        marginfi_account::place_interest_order(ctx, bank_keys, trigger, interest)
    }

    /// (user) Close an existing Order, returning rent to the user
    pub fn marginfi_account_close_order(ctx: Context<CloseOrder>) -> MarginfiResult {
        marginfi_account::close_order(ctx)
    }

    /// (user) Create a persistent same-mint auto-rebalance order: keep `mint` in the highest-yield
    /// bank among `allowed_banks`. Persists until cancelled.
    pub fn marginfi_account_place_rebalance_order(
        ctx: Context<PlaceRebalanceOrder>,
        allowed_banks: Vec<Pubkey>,
        min_improvement: Option<WrappedI80F48>,
        cooldown_seconds: Option<u64>,
        amount: Option<u64>,
        keeper_tip: Option<u64>,
    ) -> MarginfiResult {
        marginfi_account::place_rebalance_order(
            ctx,
            allowed_banks,
            min_improvement,
            cooldown_seconds,
            amount,
            keeper_tip,
        )
    }

    /// (user) Update an existing auto-rebalance order's allowlist and/or policy in place; `None`
    /// fields are left unchanged. On the order of a reverse borrow order only `min_improvement`
    /// and `cooldown_seconds` change here: the borrow order sets its banks and its tip.
    pub fn marginfi_account_update_rebalance_order(
        ctx: Context<UpdateRebalanceOrder>,
        allowed_banks: Option<Vec<Pubkey>>,
        min_improvement: Option<WrappedI80F48>,
        cooldown_seconds: Option<u64>,
        amount: Option<u64>,
        keeper_tip: Option<u64>,
    ) -> MarginfiResult {
        marginfi_account::update_rebalance_order(
            ctx,
            allowed_banks,
            min_improvement,
            cooldown_seconds,
            amount,
            keeper_tip,
        )
    }

    /// (permissionless) Fund an account's rebalance fee pool with SOL, used to pay keeper tips.
    pub fn marginfi_account_top_up_rebalance_fee_pool(
        ctx: Context<TopUpRebalanceFeePool>,
        amount: u64,
    ) -> MarginfiResult {
        marginfi_account::top_up_rebalance_fee_pool(ctx, amount)
    }

    /// (user) Withdraw SOL from an account's rebalance fee pool back to the authority.
    pub fn marginfi_account_withdraw_rebalance_fee_pool(
        ctx: Context<WithdrawRebalanceFeePool>,
        amount: u64,
    ) -> MarginfiResult {
        marginfi_account::withdraw_rebalance_fee_pool(ctx, amount)
    }

    /// Close an auto-rebalance order. The authority may cancel their own order at any time; anyone
    /// may permissionlessly close a stale order once the account was closed or it no longer holds a
    /// position in any allowed venue. Rent goes to `fee_recipient`. The order of a reverse borrow
    /// order closes with `cancel_borrow_order` instead.
    pub fn marginfi_account_close_rebalance_order(
        ctx: Context<CloseRebalanceOrder>,
    ) -> MarginfiResult {
        marginfi_account::close_rebalance_order(ctx)
    }

    /// (permissionless keeper) Begin an auto-rebalance. `moves` declares each value relocation as
    /// `(src_index, dst_index, amount)` over the banks passed in remaining_accounts; validates
    /// same-mint, allowed venues, and every move's dst APR > src + min_improvement, both now and
    /// as realized over the order's cooldown. Every bank the account owes that is not referenced
    /// follows the referenced banks, and is read when those carry different premium tags. Opens
    /// the start/end sandwich; `end_rebalance` must be the last ix; CPI forbidden.
    pub fn marginfi_account_start_rebalance<'info>(
        ctx: Context<'info, StartRebalance<'info>>,
        moves: Vec<RebalanceMove>,
        execution_seq: u64,
    ) -> MarginfiResult {
        marginfi_account::start_rebalance(ctx, moves, execution_seq)
    }

    /// (permissionless keeper) End an auto-rebalance. Re-checks dst >= src post-move, value
    /// conservation, untouched balances, and health; the order persists. The keeper tip is escrowed
    /// into the record and paid later via `settle_rebalance_tip`.
    /// * `borrow_order` account - the reverse borrow order holding the rebalance order, omitted
    ///   for any other. The moves must take that order's whole deposit into one bank, which the
    ///   order then deposits into and repays from.
    pub fn marginfi_account_end_rebalance<'info>(
        ctx: Context<'info, EndRebalance<'info>>,
    ) -> MarginfiResult {
        marginfi_account::end_rebalance(ctx)
    }

    /// (permissionless) Settle a rebalance's escrowed keeper tip after the settlement delay. Pays the
    /// recorded keeper only if the destinations realized more yield than the sources over the window
    /// (makes cross-tx rate manipulation costly); otherwise refunds the tip to the fee pool. Closes
    /// the record, returning its rent to the recorded keeper.
    pub fn marginfi_account_settle_rebalance_tip<'info>(
        ctx: Context<'info, SettleRebalanceTip<'info>>,
    ) -> MarginfiResult {
        marginfi_account::settle_rebalance_tip(ctx)
    }

    /// (permissionless keeper) Close an existing Order after the user account was closed, or it no
    /// longer has the associated positions, or the user has executed
    /// `marginfi_account_set_keeper_close_flags`. Keeper keeps the rent.
    pub fn marginfi_account_keeper_close_order(ctx: Context<KeeperCloseOrder>) -> MarginfiResult {
        marginfi_account::keeper_close_order(ctx)
    }

    /// (user) Purge flags from some balances, enabling a Keeper to call
    /// `marginfi_account_keeper_close_order` on associated Orders. Typically, use
    /// `marginfi_account_close_order` instead if trying to close an Order.
    pub fn marginfi_account_set_keeper_close_flags(
        ctx: Context<SetKeeperCloseFlags>,
        bank_keys_opt: Option<Vec<Pubkey>>,
    ) -> MarginfiResult {
        marginfi_account::set_keeper_close_flags(ctx, bank_keys_opt)
    }

    /// (permissionless keeper) Begin Order execution
    /// * Enables the Keeper to withdraw/repay associated positions until the end of the tx
    /// * Only one `StartExecuteOrder` is allowed per tx
    /// * Must appear before `EndExecuteOrder` in the tx, and before any instructions except certain
    ///   allowed ones (compute budget, kamino refresh, etc)
    /// * `EndExecuteOrder` must also appear in the tx
    /// * CPI is forbidden
    /// * Costs a small amount of rent, which is returned at the end of the tx, make sure you have
    ///   enough SOL to start the tx.
    pub fn marginfi_account_start_execute_order<'info>(
        ctx: Context<'info, StartExecuteOrder<'info>>,
    ) -> MarginfiResult {
        marginfi_account::start_execute_order(ctx)
    }

    /// (permissionless keeper) End Order execution
    /// * Closes the Order (keeper keeps the rent)
    /// * Closes the borrow position involved in the Order; the lending balance slot remains open.
    ///   If its assets are emptied, its tag is cleared and other Orders sharing it are orphaned.
    /// * User health must be "unchanged" (within Order requirements i.e. minus slippage). Keeper
    ///   may keep any slippage in excess of what was needed to complete the Order as profit.
    /// * `StartExecuteOrder` must appear earlier in the tx
    /// * Must appear last in the tx
    /// * CPI is forbidden
    /// * Returns rent for ephemeral accounts created during `StartExecuteOrder`
    pub fn marginfi_account_end_execute_order<'info>(
        ctx: Context<'info, EndExecuteOrder<'info>>,
    ) -> MarginfiResult {
        marginfi_account::end_execute_order(ctx)
    }
    /// (account authority) Deposit assets into a bank. Accrues interest, records deposit, and
    /// transfers tokens from the signer's token account to the bank's liquidity vault.
    pub fn lending_account_deposit<'info>(
        ctx: Context<'info, LendingAccountDeposit<'info>>,
        amount: u64,
        deposit_up_to_limit: Option<bool>,
    ) -> MarginfiResult {
        marginfi_account::lending_account_deposit(ctx, amount, deposit_up_to_limit)
    }

    /// (account authority, or any signer during receivership) Repay borrowed assets. Accrues
    /// interest, records repayment, and transfers tokens to the bank's liquidity vault.
    pub fn lending_account_repay<'info>(
        ctx: Context<'info, LendingAccountRepay<'info>>,
        amount: u64,
        repay_all: Option<bool>,
    ) -> MarginfiResult {
        marginfi_account::lending_account_repay(ctx, amount, repay_all)
    }

    /// (account authority, or any signer during receivership) Withdraw assets from a bank. Accrues
    /// interest, records withdrawal, transfers tokens, and runs a health check (skipped during
    /// receivership). If group rate limits are enabled, `remaining_accounts` must include the
    /// withdrawn bank's oracle group for USD pricing.
    pub fn lending_account_withdraw<'info>(
        ctx: Context<'info, LendingAccountWithdraw<'info>>,
        amount: u64,
        withdraw_all: Option<bool>,
    ) -> MarginfiResult {
        marginfi_account::lending_account_withdraw(ctx, amount, withdraw_all)
    }

    /// (account authority) Borrow assets from a bank. Accrues interest, records liability, applies
    /// origination fee, transfers tokens, and runs a health check. If group rate limits are
    /// enabled, `remaining_accounts` must include the borrowed bank's oracle group for USD
    /// pricing.
    pub fn lending_account_borrow<'info>(
        ctx: Context<'info, LendingAccountBorrow<'info>>,
        amount: u64,
    ) -> MarginfiResult {
        marginfi_account::lending_account_borrow(ctx, amount)
    }

    /// (account authority) Close a balance position with dust-level amounts.
    pub fn lending_account_close_balance(
        ctx: Context<LendingAccountCloseBalance>,
    ) -> MarginfiResult {
        marginfi_account::lending_account_close_balance(ctx)
    }

    /// (permissionless) Liquidate a lending account balance of an unhealthy marginfi account.
    /// The liquidator takes on the liability and receives discounted collateral (2.5% liquidator
    /// fee + 2.5% insurance fee).
    /// * `asset_amount` - amount of collateral to liquidate
    /// * `liquidatee_accounts` - number of remaining accounts for the liquidatee
    /// * `liquidator_accounts` - number of remaining accounts for the liquidator
    pub fn lending_account_liquidate<'info>(
        ctx: Context<'info, LendingAccountLiquidate<'info>>,
        asset_amount: u64,
        liquidatee_accounts: u8,
        liquidator_accounts: u8,
    ) -> MarginfiResult {
        marginfi_account::lending_account_liquidate(
            ctx,
            asset_amount,
            liquidatee_accounts,
            liquidator_accounts,
        )
    }

    /// (account authority) Start a flash loan. Must have a corresponding `end_flashloan` ix in the
    /// same tx. Health checks are skipped until the flash loan ends.
    pub fn lending_account_start_flashloan(
        ctx: Context<LendingAccountStartFlashloan>,
        end_index: u64,
    ) -> MarginfiResult {
        marginfi_account::lending_account_start_flashloan(ctx, end_index)
    }

    /// (account authority) End a flash loan and run the health check.
    pub fn lending_account_end_flashloan<'info>(
        ctx: Context<'info, LendingAccountEndFlashloan<'info>>,
    ) -> MarginfiResult {
        marginfi_account::lending_account_end_flashloan(ctx)
    }

    /// (account authority) Set the wallet whose canonical ATA will receive off-chain emissions.
    pub fn marginfi_account_update_emissions_destination_account(
        ctx: Context<MarginfiAccountUpdateEmissionsDestinationAccount>,
    ) -> MarginfiResult {
        marginfi_account::marginfi_account_update_emissions_destination_account(ctx)
    }

    // Operational instructions

    /// (permissionless) Accrue interest on a bank, updating share values and collecting fees.
    pub fn lending_pool_accrue_bank_interest(
        ctx: Context<LendingPoolAccrueBankInterest>,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_accrue_bank_interest(ctx)
    }

    /// (permissionless) Resize the group account to the v2 layout size; `payer` funds the
    /// added rent.
    pub fn lending_pool_resize_group_account(
        ctx: Context<LendingPoolResizeGroupAccount>,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_resize_group_account(ctx)
    }

    /// (user) Place a borrow order: a persistent order on a borrow of `amount` from a bank, whose
    /// borrowed funds are deposited into one bank and stay there. Charges the flat order-init fee.
    /// * open_below_apr - a keeper borrows while the rate the bank realized over `window_seconds`,
    ///   plus the account's variable-borrow premium, is under this. It fills what fits under the
    ///   level and stays open for the rest. Omit or pass zero for an order that never borrows:
    ///   it takes over the borrow the account already has in the bank, up to `amount`, as its
    ///   fill. An order with an open trigger refuses a bank that charges an origination fee.
    /// * close_above_apr - a keeper repays from the deposit once that cost is over this. Omit or
    ///   pass zero to leave the borrow open. An order needs at least one trigger.
    /// * keeper_tip - lamports paid to the keeper from the account's fee pool per open and close.
    /// * open_above_spread - also open while the bank deposited into pays this much more than the
    ///   borrow costs, premium included; either trigger opens. Omit or pass zero for none.
    /// * close_below_spread - also repay once that spread falls under this; either trigger
    ///   closes. Omit or pass zero for none.
    /// * fill_to_health - when true, the `amount` given is ignored. Each open is measured against
    ///   the most the account may hold with all it owes `BORROW_ORDER_HEALTH_BUFFER` larger, at
    ///   initial and at maintenance health, and sets `amount` to what the order then holds.
    /// * remaining accounts - the one same-mint bank the funds are deposited into: native, or on
    ///   Kamino, Drift or JupLend. An order with no open trigger needs a deposit there already.
    #[allow(clippy::too_many_arguments)]
    pub fn marginfi_account_place_borrow_order<'info>(
        ctx: Context<'info, PlaceBorrowOrder<'info>>,
        amount: u64,
        open_below_apr: Option<u32>,
        close_above_apr: Option<u32>,
        cooldown_seconds: Option<u32>,
        window_seconds: Option<u32>,
        keeper_tip: Option<u64>,
        open_above_spread: Option<u32>,
        close_below_spread: Option<u32>,
        fill_to_health: Option<bool>,
    ) -> MarginfiResult {
        marginfi_account::place_borrow_order(
            ctx,
            amount,
            open_below_apr,
            close_above_apr,
            cooldown_seconds,
            window_seconds,
            keeper_tip,
            open_above_spread,
            close_below_spread,
            fill_to_health,
        )
    }

    /// (user) Place a wallet borrow order: one whose borrowed funds go to the authority's wallet,
    /// and whose close repays by selling a deposit the account holds. It takes no spread.
    /// Otherwise the same as `place_borrow_order`.
    /// * close_above_apr - a keeper repays once the cost is over this, by selling the deposit in
    ///   the collateral bank.
    /// * max_slippage - the most collateral a close may sell over the worth of what it repays,
    ///   as a share of that worth at oracle prices. Encoded via `centi_to_u32`.
    /// * remaining accounts - with a close level, the one bank whose deposit a close sells:
    ///   native, staked, or on Kamino, Drift or JupLend. The account must hold a deposit there.
    #[allow(clippy::too_many_arguments)]
    pub fn marginfi_account_place_wallet_borrow_order<'info>(
        ctx: Context<'info, PlaceBorrowOrder<'info>>,
        amount: u64,
        open_below_apr: Option<u32>,
        close_above_apr: Option<u32>,
        cooldown_seconds: Option<u32>,
        window_seconds: Option<u32>,
        keeper_tip: Option<u64>,
        max_slippage: Option<u32>,
        fill_to_health: Option<bool>,
    ) -> MarginfiResult {
        marginfi_account::place_wallet_borrow_order(
            ctx,
            amount,
            open_below_apr,
            close_above_apr,
            cooldown_seconds,
            window_seconds,
            keeper_tip,
            max_slippage,
            fill_to_health,
        )
    }

    /// (user) Place a reverse borrow order: one that lists several banks its deposit may sit in.
    /// An open deposits into the first listed bank while the order holds no deposit, later opens
    /// join that deposit, and a close repays from it. Also places the account's rebalance order
    /// for the mint over the same banks, which moves the deposit to the one that pays most while
    /// the order holds one. Otherwise the same as `place_borrow_order`.
    /// * keeper_tip - also the rebalance order's tip for moving the whole deposit.
    /// * min_improvement, rebalance_cooldown_seconds - the rebalance order's policy; omitted, a 5%
    ///   improvement and 24 hours.
    /// * remaining accounts - two to `MAX_BORROW_ORDER_DESTINATIONS` same-mint banks, the one
    ///   opens deposit into first: native, or on Kamino, Drift or JupLend. An order with no open
    ///   trigger takes the first of them the account holds a deposit in.
    #[allow(clippy::too_many_arguments)]
    pub fn marginfi_account_place_reverse_borrow_order<'info>(
        ctx: Context<'info, PlaceReverseBorrowOrder<'info>>,
        amount: u64,
        open_below_apr: Option<u32>,
        close_above_apr: Option<u32>,
        cooldown_seconds: Option<u32>,
        window_seconds: Option<u32>,
        keeper_tip: Option<u64>,
        open_above_spread: Option<u32>,
        close_below_spread: Option<u32>,
        fill_to_health: Option<bool>,
        min_improvement: Option<WrappedI80F48>,
        rebalance_cooldown_seconds: Option<u64>,
    ) -> MarginfiResult {
        marginfi_account::place_reverse_borrow_order(
            ctx,
            amount,
            open_below_apr,
            close_above_apr,
            cooldown_seconds,
            window_seconds,
            keeper_tip,
            open_above_spread,
            close_below_spread,
            fill_to_health,
            min_improvement,
            rebalance_cooldown_seconds,
        )
    }

    /// (user) Modify a live borrow order in place; `None` fields are left unchanged, and a zero
    /// level or spread removes that trigger. `fill_to_health` turns filling to the account's
    /// health on or off: while it is on the `amount` given is ignored, and turning it off keeps the
    /// amount the order has unless the update gives one.
    /// * `rebalance_order` account - a reverse order's rebalance order, which takes the order's
    ///   tip and banks. Omitted for any other order.
    /// * remaining accounts - when passed, they replace the banks the order names: the one bank
    ///   of a borrow order, the two to `MAX_BORROW_ORDER_DESTINATIONS` banks of a reverse order,
    ///   or the one collateral bank of a wallet order. The bank holding the order's deposit stays
    ///   listed.
    #[allow(clippy::too_many_arguments)]
    pub fn marginfi_account_update_borrow_order<'info>(
        ctx: Context<'info, UpdateBorrowOrder<'info>>,
        amount: Option<u64>,
        open_below_apr: Option<u32>,
        close_above_apr: Option<u32>,
        cooldown_seconds: Option<u32>,
        window_seconds: Option<u32>,
        keeper_tip: Option<u64>,
        open_above_spread: Option<u32>,
        close_below_spread: Option<u32>,
        max_slippage: Option<u32>,
        fill_to_health: Option<bool>,
    ) -> MarginfiResult {
        marginfi_account::update_borrow_order(
            ctx,
            amount,
            open_below_apr,
            close_above_apr,
            cooldown_seconds,
            window_seconds,
            keeper_tip,
            open_above_spread,
            close_below_spread,
            max_slippage,
            fill_to_health,
        )
    }

    /// (user) Cancel a borrow order that holds no borrow, returning rent to `fee_recipient`. An
    /// order that holds one is closed with `close_borrow_order`.
    /// * `rebalance_order` account - a reverse order's rebalance order, closed with it. Omitted
    ///   for any other order.
    pub fn marginfi_account_cancel_borrow_order(ctx: Context<CloseBorrowOrder>) -> MarginfiResult {
        marginfi_account::cancel_borrow_order(ctx)
    }

    /// (user) Close a borrow order, whatever it holds, returning rent to `fee_recipient`. The
    /// account keeps its balances as they are: the borrow the order opened or took over, its
    /// collateral, and the deposit in the bank it sits in. Nothing repays the borrow afterwards,
    /// and a reverse order's deposit is no longer moved. The balances keep their order tags until
    /// `set_keeper_close_flags` clears them.
    /// * `rebalance_order` account - a reverse order's rebalance order, closed with it. Omitted
    ///   for any other order.
    pub fn marginfi_account_close_borrow_order(ctx: Context<CloseBorrowOrder>) -> MarginfiResult {
        marginfi_account::close_borrow_order(ctx)
    }

    /// (permissionless keeper) Begin a borrow-order open. Refuses an order with no open trigger,
    /// and a bank that charges an origination fee. Gates on the bank's realized rate unless the
    /// order has an open spread, then grants the keeper borrow authority for the rest of the
    /// transaction. The borrow leg takes what fits under the order's triggers to within a granule,
    /// and the deposit leg is the destination bank's own: native, Kamino, Drift or JupLend. Each
    /// venue's refresh instructions may appear. `end_borrow_order_open` adds the account's premium
    /// and must be last; CPI is forbidden.
    /// * `asset_bank` account - the bank the fill deposits into: the one holding the order's
    ///   deposit, or the first listed bank while it holds none. Omitted for a wallet order.
    pub fn marginfi_account_start_borrow_order_open<'info>(
        ctx: Context<'info, StartBorrowOrderFill<'info>>,
    ) -> MarginfiResult {
        marginfi_account::start_borrow_order_open(ctx)
    }

    /// (permissionless keeper) End a borrow-order open. Proves the borrow was at least a granule
    /// and that the window's rates and the rates it left clear the open level or the open spread
    /// and meet no close trigger, premium included, with no more than a granule to spare (or that
    /// it exhausted the order, the bank's liquidity or a bank limit), that an order with a
    /// destination bank deposited what was borrowed without raising the premium another debt
    /// pays, and that the account is still healthy. An order that fills to the account's health
    /// is judged against all its health admits under the health buffer, at initial and at
    /// maintenance health, and a fill past that is refused.
    /// * remaining accounts - the bank the fill deposits into, as `[bank (writable)] [JupLend
    ///   TokenReserve] [reward accounts] [oracles]`, and none for a wallet order. The reward
    ///   accounts are passed when the order has a spread. The account's health accounts follow.
    pub fn marginfi_account_end_borrow_order_open<'info>(
        ctx: Context<'info, EndBorrowOrderFill<'info>>,
    ) -> MarginfiResult {
        marginfi_account::end_borrow_order_open(ctx)
    }

    /// (permissionless keeper) Begin a borrow-order close. Gates on the bank's realized and
    /// current rates, each plus the premium the debt pays, sitting over the order's close level,
    /// or on both leaving the destination's supply rate less than the close spread ahead, and on
    /// the order holding debt. Then grants the keeper withdraw and repay authority for the rest of
    /// the transaction. The legs must repay all the order's deposit or collateral can cover, up to
    /// the debt. A wallet order's close withdraws its collateral, and Jupiter, Titan and DFlow
    /// swaps may appear to sell it. `end_borrow_order_close` must be last; CPI is forbidden.
    /// * `asset_bank` account - the bank the close withdraws from: the one holding the order's
    ///   deposit, or a wallet order's collateral bank.
    /// * remaining accounts - for a close on the spread, the destination bank as `[bank
    ///   (writable)] [JupLend TokenReserve] [reward accounts] [oracles]`. For a wallet order,
    ///   the account's health accounts, which the price breaker reads.
    pub fn marginfi_account_start_borrow_order_close<'info>(
        ctx: Context<'info, StartBorrowOrderFill<'info>>,
    ) -> MarginfiResult {
        marginfi_account::start_borrow_order_close(ctx)
    }

    /// (permissionless keeper) End a borrow-order close. Proves the repay covered what the
    /// order's deposit or collateral could pay and stayed within what the order owes, and that
    /// the account is still healthy. A withdraw from the order's deposit took no more than was
    /// paid. A wallet order's sale took collateral worth no more than what was paid plus the
    /// order's `max_slippage`, with the collateral valued at the high end of its oracle price
    /// band and the debt at the low end.
    /// * remaining accounts - the bank withdrawn from as `[bank] [JupLend TokenReserve]
    ///   [oracles]`, then for a wallet order the borrow bank as `[bank] [oracles]`, then the
    ///   account's health accounts.
    pub fn marginfi_account_end_borrow_order_close<'info>(
        ctx: Context<'info, EndBorrowOrderFill<'info>>,
    ) -> MarginfiResult {
        marginfi_account::end_borrow_order_close(ctx)
    }

    /// (permissionless) Resize a v1-sized bank account to the current struct size; `payer`
    /// funds the added rent.
    pub fn lending_pool_resize_bank_account(
        ctx: Context<LendingPoolResizeBankAccount>,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_resize_bank_account(ctx)
    }

    /// (permissionless) Resize the fee-state account to the v2 layout size; `payer` funds the
    /// added rent.
    pub fn resize_global_fee_state(ctx: Context<ResizeGlobalFeeState>) -> MarginfiResult {
        marginfi_group::resize_global_fee_state(ctx)
    }

    /// (permissionless) Transfer accrued fees from the liquidity vault to insurance/fee/program
    /// vaults.
    pub fn lending_pool_collect_bank_fees<'info>(
        ctx: Context<'info, LendingPoolCollectBankFees<'info>>,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_collect_bank_fees(ctx)
    }

    /// (permissionless) Sweep realized variable-borrow premium from the liquidity vault to the
    /// canonical ATA of `FeeState.premium_wallet` for the bank's mint.
    pub fn lending_pool_collect_bank_premium_fees<'info>(
        ctx: Context<'info, LendingPoolCollectBankPremiumFees<'info>>,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_collect_bank_premium_fees(ctx)
    }

    /// (admin only) Withdraw collected group fees from the fee vault.
    pub fn lending_pool_withdraw_fees<'info>(
        ctx: Context<'info, LendingPoolWithdrawFees<'info>>,
        amount: u64,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_withdraw_fees(ctx, amount)
    }

    /// (permissionless) Withdraw group fees to the pre-configured `fees_destination_account`.
    pub fn lending_pool_withdraw_fees_permissionless<'info>(
        ctx: Context<'info, LendingPoolWithdrawFeesPermissionless<'info>>,
        amount: u64,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_withdraw_fees_permissionless(ctx, amount)
    }

    /// (admin only) Set the destination wallet for permissionless fee withdrawals.
    pub fn lending_pool_update_fees_destination_account<'info>(
        ctx: Context<'info, LendingPoolUpdateFeesDestinationAccount<'info>>,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_update_fees_destination_account(ctx)
    }

    /// (admin only) Withdraw from the insurance vault.
    pub fn lending_pool_withdraw_insurance<'info>(
        ctx: Context<'info, LendingPoolWithdrawInsurance<'info>>,
        amount: u64,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_withdraw_insurance(ctx, amount)
    }

    /// (admin only) Close a bank. Requires CLOSE_ENABLED_FLAG and zero positions/shares.
    ///
    /// Pass `force_close = Some(true)` to bypass the CLOSE_ENABLED_FLAG and open-position checks
    /// (zero-shares/emissions are still required). Forcing a bank closed is **VERY DANGEROUS**.
    /// Only do it if a Bank was fundamentally broken in some way. The admin **MUST ENSURE** that:
    ///
    /// * **NO USER** has a Balance in this bank (zero-shares on the bank  is not sufficient to
    ///   guarantee this, a user can have a zero-share Balance, this could brick their account.)
    /// * fee and insurance vault balances are withdrawn (unless you don't care if they are lost
    ///   **FOREVER**).
    /// * all three vault token-account balances are zero (or you don't care if anything remaining
    ///   is lost **FOREVER**), including the liquidity vault
    /// * all three outstanding-fee fields are zero (or you don't care if anything remaining is lost
    ///   **FOREVER**)
    pub fn lending_pool_close_bank(
        ctx: Context<LendingPoolCloseBank>,
        force_close: Option<bool>,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_close_bank(ctx, force_close)
    }

    /// (account authority) Transfer all positions to a new account under a new authority. The old
    /// account is disabled. Pays a flat SOL fee to the protocol.
    pub fn transfer_to_new_account(ctx: Context<TransferToNewAccount>) -> MarginfiResult {
        marginfi_account::transfer_to_new_account(ctx)
    }

    /// (account authority) Same as `transfer_to_new_account` except the resulting account is a PDA
    ///
    /// seeds:
    /// - marginfi_group
    /// - authority: The account authority (owner)  
    /// - account_index: A u16 value to allow multiple accounts per authority
    /// - third_party_id: Optional u16 for third-party tagging. Seeds < PDA_FREE_THRESHOLD can be
    ///   used freely. For a dedicated seed used by just your program (via CPI), contact us.
    pub fn transfer_to_new_account_pda(
        ctx: Context<TransferToNewAccountPda>,
        account_index: u16,
        third_party_id: Option<u16>,
    ) -> MarginfiResult {
        marginfi_account::transfer_to_new_account_pda(ctx, account_index, third_party_id)
    }

    /// Freeze a marginfi account with the fast admin, or unfreeze it with the slow governance
    /// admin. A frozen account can only be operated on by the slow governance admin.
    pub fn marginfi_account_set_freeze(
        ctx: Context<SetAccountFreeze>,
        frozen: bool,
    ) -> MarginfiResult {
        marginfi_account::set_account_freeze(ctx, frozen)
    }

    /// (account authority) Close a marginfi account. Requires all balances to be empty and no
    /// active flags (disabled, flashloan, receivership).
    pub fn marginfi_account_close(ctx: Context<MarginfiAccountClose>) -> MarginfiResult {
        marginfi_account::close_account(ctx)
    }

    /// (permissionless) Close an account that is empty, inactive for >60 days, and has no
    /// blocking state flags. Rent is returned to the group's global fee wallet.
    pub fn admin_close_account(ctx: Context<AdminCloseAccount>) -> MarginfiResult {
        marginfi_account::admin_close_account(ctx)
    }

    /// (Permissionless) Refresh the internal risk engine health cache. Useful for liquidators and
    /// other consumers that want to see the internal risk state of a user account. This cache is
    /// read-only and serves no purpose except being populated by this ix.
    /// * remaining accounts expected in the same order as borrow, etc. I.e., for each balance the
    ///   user has, pass bank and oracle: <bank1, oracle1, bank2, oracle2>
    pub fn lending_account_pulse_health<'info>(
        ctx: Context<'info, PulseHealth<'info>>,
    ) -> MarginfiResult {
        marginfi_account::lending_account_pulse_health(ctx)
    }

    /// (Permissionless) Batch-sync balance-derived indexer flags for existing accounts.
    /// Pass MarginfiAccounts as writable remaining_accounts.
    pub fn sync_indexer_flags<'info>(
        ctx: Context<'info, SyncIndexerFlags<'info>>,
    ) -> MarginfiResult {
        marginfi_account::sync_indexer_flags(ctx)
    }

    /// (Permissionless) Refresh the cached oracle price for a bank and record a rate reading.
    /// While the protocol is paused, a native bank takes no reading.
    pub fn lending_pool_pulse_bank_price_cache<'info>(
        ctx: Context<'info, LendingPoolPulseBankPriceCache<'info>>,
    ) -> MarginfiResult {
        marginfi_group::lending_pool_pulse_bank_price_cache(ctx)
    }

    /// (Runs once per program) Configures the fee state account, where the global admin sets fees
    /// that are assessed to the protocol
    pub fn init_global_fee_state(
        ctx: Context<InitFeeState>,
        admin: Pubkey,
        fee_wallet: Pubkey,
        bank_init_flat_sol_fee: u32,
        liquidation_flat_sol_fee: u32,
        order_init_flat_sol_fee: u32,
        program_fee_fixed: WrappedI80F48,
        program_fee_rate: WrappedI80F48,
        liquidation_max_fee: WrappedI80F48,
        order_execution_max_fee: WrappedI80F48,
    ) -> MarginfiResult {
        marginfi_group::initialize_fee_state(
            ctx,
            admin,
            fee_wallet,
            bank_init_flat_sol_fee,
            liquidation_flat_sol_fee,
            order_init_flat_sol_fee,
            program_fee_fixed,
            program_fee_rate,
            liquidation_max_fee,
            order_execution_max_fee,
        )
    }

    /// (global fee admin only) Adjust the variable-borrow premium wallet on the fee state.
    pub fn edit_fee_state_premium(
        ctx: Context<EditFeeStatePremium>,
        premium_wallet: Pubkey,
    ) -> MarginfiResult {
        marginfi_group::edit_fee_state_premium(ctx, premium_wallet)
    }

    /// (global fee admin only) Adjust fees, admin, wallet, or pause delegate admin
    pub fn edit_global_fee_state(
        ctx: Context<EditFeeState>,
        admin: Option<Pubkey>,
        fee_wallet: Option<Pubkey>,
        bank_init_flat_sol_fee: Option<u32>,
        liquidation_flat_sol_fee: Option<u32>,
        order_init_flat_sol_fee: Option<u32>,
        program_fee_fixed: Option<WrappedI80F48>,
        program_fee_rate: Option<WrappedI80F48>,
        liquidation_max_fee: Option<WrappedI80F48>,
        order_execution_max_fee: Option<WrappedI80F48>,
        pause_delegate_admin: Option<Pubkey>,
        account_transfer_fee: Option<u32>,
    ) -> MarginfiResult {
        marginfi_group::edit_fee_state(
            ctx,
            admin,
            fee_wallet,
            bank_init_flat_sol_fee,
            liquidation_flat_sol_fee,
            order_init_flat_sol_fee,
            program_fee_fixed,
            program_fee_rate,
            liquidation_max_fee,
            order_execution_max_fee,
            pause_delegate_admin,
            account_transfer_fee,
        )
    }

    /// (Permissionless) Force any group to adopt the current FeeState settings
    pub fn propagate_fee_state(ctx: Context<PropagateFee>) -> MarginfiResult {
        marginfi_group::propagate_fee(ctx)
    }

    /// (global fee admin only) Enable or disable program fees for any group. Does not require the
    /// group admin to sign: the global fee state admin can turn program fees on or off for any
    /// group
    pub fn config_group_fee(
        ctx: Context<ConfigGroupFee>,
        enable_program_fee: bool,
    ) -> MarginfiResult {
        marginfi_group::config_group_fee(ctx, enable_program_fee)
    }

    /// (slow governance_admin only) Init the Staked Settings account, which is used to create staked
    /// collateral banks, and must run before any staked collateral bank can be created with
    /// `add_pool_permissionless`. Running this ix effectively opts the group into the staked
    /// collateral feature.
    pub fn init_staked_settings(
        ctx: Context<InitStakedSettings>,
        settings: StakedSettingsConfig,
    ) -> MarginfiResult {
        marginfi_group::initialize_staked_settings(ctx, settings)
    }

    /// (slow governance_admin only) Edit the staked collateral settings for the group, other than
    /// the circuit breaker (see `edit_staked_settings_fast`).
    pub fn edit_staked_settings(
        ctx: Context<EditStakedSettings>,
        settings: StakedSettingsEditConfig,
    ) -> MarginfiResult {
        marginfi_group::edit_staked_settings(ctx, settings)
    }

    /// (admin only) Edit the circuit breaker settings that staked collateral banks inherit.
    pub fn edit_staked_settings_fast(
        ctx: Context<EditStakedSettingsFast>,
        settings: StakedSettingsEditConfigFast,
    ) -> MarginfiResult {
        marginfi_group::edit_staked_settings_fast(ctx, settings)
    }

    /// (permissionless) Propagate updated staked settings to a staked collateral bank.
    pub fn propagate_staked_settings(ctx: Context<PropagateStakedSettings>) -> MarginfiResult {
        marginfi_group::propagate_staked_settings(ctx)
    }

    /// (permissionless) Begin receivership liquidation on an unhealthy account. Snapshots health
    /// and marks the account in receivership. Must have `end_liquidation` as the last ix in the tx.
    pub fn start_liquidation<'info>(
        ctx: Context<'info, StartLiquidation<'info>>,
    ) -> MarginfiResult {
        marginfi_account::start_liquidation(ctx)
    }

    /// (liquidation_receiver, set in start_liquidation) End receivership liquidation. Validates
    /// health improved and seized assets are within fee limits. Charges a flat SOL fee.
    pub fn end_liquidation<'info>(ctx: Context<'info, EndLiquidation<'info>>) -> MarginfiResult {
        marginfi_account::end_liquidation(ctx)
    }

    /// (risk_admin only) Begin forced deleverage on an account. Similar to start_liquidation but
    /// does not require the account to be unhealthy.
    pub fn start_deleverage<'info>(ctx: Context<'info, StartDeleverage<'info>>) -> MarginfiResult {
        marginfi_account::start_deleverage(ctx)
    }

    /// (risk_admin only) End forced deleverage. Validates health did not worsen.
    pub fn end_deleverage<'info>(ctx: Context<'info, EndDeleverage<'info>>) -> MarginfiResult {
        marginfi_account::end_deleverage(ctx)
    }

    /// (global_fee_admin or pause_delegate_admin only) Pause the protocol. Auto-expires after 6
    /// hours. Limited to 3 pauses per day and 4 consecutive pauses.
    pub fn panic_pause(ctx: Context<PanicPause>) -> MarginfiResult {
        marginfi_group::panic_pause(ctx)
    }

    /// (global_fee_admin only) Unpause the protocol before auto-expiry.
    pub fn panic_unpause(ctx: Context<PanicUnpause>) -> MarginfiResult {
        marginfi_group::panic_unpause(ctx)
    }

    /// (permissionless) Unpause the protocol when pause time has expired
    pub fn panic_unpause_permissionless(
        ctx: Context<PanicUnpausePermissionless>,
    ) -> MarginfiResult {
        marginfi_group::panic_unpause_permissionless(ctx)
    }

    /// (permissionless) pay the rent to open metadata for a bank. The bank account does not have
    /// to exist yet — callers can pre-create metadata for an upcoming bank pubkey at their own
    /// rent expense. When the bank is initialized and its seed is on-chain, the PDA is verified.
    pub fn init_bank_metadata(ctx: Context<InitBankMetadata>) -> MarginfiResult {
        marginfi_group::init_bank_metadata(ctx)
    }

    /// (metadata admin only) Write ticker/description for an initialized bank. The bank account
    /// must exist; when its seed is on-chain, the canonical PDA is verified.
    pub fn write_bank_metadata(
        ctx: Context<WriteBankMetadata>,
        ticker: Option<Vec<u8>>,
        description: Option<Vec<u8>>,
    ) -> MarginfiResult {
        marginfi_group::write_bank_metadata(ctx, ticker, description)
    }

    /// (metadata admin only) Write ticker/description before bank initialization, for canonical
    /// seeded banks only.
    pub fn write_bank_metadata_pre_init(
        ctx: Context<WriteBankMetadataPreInit>,
        bank_seed: u64,
        ticker: Option<Vec<u8>>,
        description: Option<Vec<u8>>,
    ) -> MarginfiResult {
        marginfi_group::write_bank_metadata_pre_init(ctx, bank_seed, ticker, description)
    }

    /// (admin or delegate_limit_admin) Set the daily withdrawal limit for deleverages per group.
    pub fn configure_deleverage_withdrawal_limit(
        ctx: Context<ConfigureDeleverageWithdrawalLimit>,
        limit: u32,
    ) -> MarginfiResult {
        marginfi_group::configure_deleverage_withdrawal_limit(ctx, limit)
    }

    /// (delegate_flow_admin only) Update the deleverage daily withdraw outflow with
    /// aggregated data. The delegate flow admin aggregates
    /// `DeleverageWithdrawFlowEvent` events off-chain and calls this instruction at intervals.
    pub fn update_deleverage_withdrawals(
        ctx: Context<UpdateDeleverageWithdrawals>,
        outflow_usd: u32,
        update_seq: u64,
        event_start_slot: u64,
        event_end_slot: u64,
    ) -> MarginfiResult {
        marginfi_group::update_deleverage_withdrawals(
            ctx,
            outflow_usd,
            update_seq,
            event_start_slot,
            event_end_slot,
        )
    }

    /// (admin or delegate_limit_admin) Configure bank-level rate limits for withdraw/borrow.
    /// Rate limits track net outflow in native tokens. Deposits offset withdraws.
    /// Set to 0 to disable. Hourly and daily windows are independent.
    pub fn configure_bank_rate_limits(
        ctx: Context<ConfigureBankRateLimits>,
        hourly_max_outflow: Option<u64>,
        daily_max_outflow: Option<u64>,
    ) -> MarginfiResult {
        marginfi_group::configure_bank_rate_limits(ctx, hourly_max_outflow, daily_max_outflow)
    }

    /// (admin or delegate_limit_admin) Configure group-level rate limits for withdraw/borrow.
    /// Rate limits track aggregate net outflow in USD.
    /// Example: $10M = 10_000_000. Set to 0 to disable.
    pub fn configure_group_rate_limits(
        ctx: Context<ConfigureGroupRateLimits>,
        hourly_max_outflow_usd: Option<u64>,
        daily_max_outflow_usd: Option<u64>,
    ) -> MarginfiResult {
        marginfi_group::configure_group_rate_limits(
            ctx,
            hourly_max_outflow_usd,
            daily_max_outflow_usd,
        )
    }

    /// (delegate_flow_admin only) Update the group rate limiter with aggregated
    /// inflow/outflow. The delegate flow admin aggregates
    /// `RateLimitFlowEvent` events off-chain, converts to USD, and calls this instruction at
    /// intervals to update group rate limiter state.
    pub fn update_group_rate_limiter(
        ctx: Context<UpdateGroupRateLimiter>,
        outflow_usd: Option<u64>,
        inflow_usd: Option<u64>,
        update_seq: u64,
        event_start_slot: u64,
        event_end_slot: u64,
    ) -> MarginfiResult {
        marginfi_group::update_group_rate_limiter(
            ctx,
            outflow_usd,
            inflow_usd,
            update_seq,
            event_start_slot,
            event_end_slot,
        )
    }

    /// (risk admin only) Purge a user's lending balance on a bank being sunset, without paying the
    /// user anything. Only usable after all the debt has been settled on a bank in deleveraging
    /// mode, i.e. `TOKENLESS_REPAYMENTS_ALLOWED` and `TOKENLESS_REPAYMENTS_COMPLETE`. Used to clear
    /// abandoned lending positions in a now-worthless bank so it can be closed via
    /// `lending_pool_close_bank`.
    pub fn purge_deleverage_balance(
        ctx: Context<LendingAccountPurgeDelevBalance>,
    ) -> MarginfiResult {
        marginfi_account::lending_account_purge_delev_balance(ctx)
    }

    /****** Kamino integration instructions *****/

    /// (permissionless) Initialize a Kamino obligation for a marginfi bank
    /// * amount - In token, in native decimals. Must be >10 (i.e. 10 lamports, not 10 tokens). Lost
    ///   forever. Generally, try to make this the equivalent of around $1, in case Kamino ever
    ///   rounds small balances down to zero.
    pub fn kamino_init_obligation(
        ctx: Context<KaminoInitObligation>,
        amount: u64,
    ) -> MarginfiResult {
        kamino::kamino_init_obligation(ctx, amount)
    }

    /// (user) Deposit into a Kamino pool through a marginfi account
    /// * amount - in the liquidity token (e.g. if there is a Kamino USDC bank, pass the amount of
    ///   USDC desired), in native decimals.
    /// * refresh_reserve - defaults to false. When true, refresh the reserve and then the
    ///   obligation before calculating amounts. The reserve refresh skips oracle price updates;
    ///   callers may need a separate Kamino price refresh. When false, callers must supply the
    ///   necessary reserve and obligation refreshes before this instruction.
    pub fn kamino_deposit<'info>(
        ctx: Context<'info, KaminoDeposit<'info>>,
        amount: u64,
        refresh_reserve: Option<bool>,
    ) -> MarginfiResult {
        kamino::kamino_deposit(ctx, amount, refresh_reserve)
    }

    /// (user) Withdraw from a Kamino pool through a marginfi account
    /// * amount - in the collateral token (NOT liquidity token), in native decimals. Must convert
    ///     from collateral to liquidity token amounts using the current exchange rate.
    /// * if group rate limits are enabled, include the withdrawn bank's oracle group in
    ///   `remaining_accounts`
    /// * flags - optional bitflags:
    ///   - bit 0 (`0x01`): withdraw all
    ///   - bit 1 (`0x02`): refresh the reserve and then the obligation before calculating amounts
    ///     (the reserve refresh skips oracle price updates)
    ///   With bit 1 unset, callers must supply the necessary reserve and obligation refreshes.
    ///   A separate Kamino price refresh may still be needed when bit 1 is set.
    pub fn kamino_withdraw<'info>(
        ctx: Context<'info, KaminoWithdraw<'info>>,
        amount: u64,
        flags: Option<u8>,
    ) -> MarginfiResult {
        kamino::kamino_withdraw(ctx, amount, flags)
    }

    /// (governance_admin only) Add a Kamino bank to the group. Pass the oracle and reserve in remaining
    /// accounts 0 and 1 respectively.
    pub fn lending_pool_add_bank_kamino(
        ctx: Context<LendingPoolAddBankKamino>,
        bank_config: state::kamino::KaminoConfigCompact,
        bank_seed: u64,
    ) -> MarginfiResult {
        kamino::lending_pool_add_bank_kamino(ctx, bank_config, bank_seed)
    }

    /// (permissionless) Refresh a JupLend bank's global, token and Earn-position emergency state.
    /// Changes at Fluid take effect in health checks only after this instruction is called.
    pub fn propagate_juplend_emergency(ctx: Context<PropagateJuplendEmergency>) -> MarginfiResult {
        juplend::propagate_juplend_emergency(ctx)
    }

    /// (permissionless) Copy the emergency flag of a Kamino lending market onto a bank in that
    /// market. While set, the bank backs no new borrowing, exactly as a bank on a reserve in
    /// emergency mode does. Clearing the flag works the same way, once Kamino resumes the market.
    pub fn propagate_kamino_market_emergency(
        ctx: Context<PropagateKaminoMarketEmergency>,
    ) -> MarginfiResult {
        kamino::propagate_kamino_market_emergency(ctx)
    }

    /// (permissionless) Harvest the specified reward index from the Kamino Farm attached to this
    /// bank. Rewards are always sent to the global fee wallet's canonical ATA.
    ///
    /// * `reward_index` — index of the reward token in the Kamino Farm's reward list
    pub fn kamino_harvest_reward(
        ctx: Context<KaminoHarvestReward>,
        reward_index: u64,
    ) -> MarginfiResult {
        kamino::kamino_harvest_reward(ctx, reward_index)
    }

    // Drift integration instructions

    /// (governance_admin only) Add a Drift bank to the group.
    pub fn lending_pool_add_bank_drift(
        ctx: Context<LendingPoolAddBankDrift>,
        bank_config: state::drift::DriftConfigCompact,
        bank_seed: u64,
    ) -> MarginfiResult {
        drift::lending_pool_add_bank_drift(ctx, bank_config, bank_seed)
    }

    /// (permissionless) Initialize a Drift user and user stats for a marginfi bank
    /// Creates user with sub_account_id = 0 and empty name
    /// Requires a minimum deposit to ensure the account remains active
    /// * amount - minimum deposit amount (at least 10 units) in native decimals
    pub fn drift_init_user(ctx: Context<DriftInitUser>, amount: u64) -> MarginfiResult {
        drift::drift_init_user(ctx, amount)
    }

    /// (user) Deposit into a Drift spot market through a marginfi account
    /// * amount - in the underlying token (e.g., USDC), in native decimals
    pub fn drift_deposit(ctx: Context<DriftDeposit>, amount: u64) -> MarginfiResult {
        drift::drift_deposit(ctx, amount)
    }

    /// (user) Withdraw from a Drift spot market through a marginfi account
    /// * amount - in the underlying token (e.g., USDC), in native decimals
    /// * if group rate limits are enabled, include the withdrawn bank's oracle group in
    ///   `remaining_accounts`
    /// * withdraw_all - if true, withdraws entire position
    pub fn drift_withdraw<'info>(
        ctx: Context<'info, DriftWithdraw<'info>>,
        amount: u64,
        withdraw_all: Option<bool>,
    ) -> MarginfiResult {
        drift::drift_withdraw(ctx, amount, withdraw_all)
    }

    /// (permissionless) Harvest rewards from admin deposits in Drift spot markets.
    /// Rewards are always sent to the global fee wallet's canonical ATA.
    /// The harvest spot market must be different from the bank's main drift spot market.
    pub fn drift_harvest_reward<'info>(
        ctx: Context<'info, DriftHarvestReward<'info>>,
    ) -> MarginfiResult {
        drift::drift_harvest_reward(ctx)
    }

    /// (permissionless) Claim a Drift bad-debt portal allocation for a Drift bank.
    /// The merkle claimant is the bank's liquidity_vault_authority PDA, and claimed tokens are
    /// swept to the global fee wallet's canonical ATA.
    pub fn drift_claim_bad_debt<'info>(
        ctx: Context<'info, DriftClaimBadDebt<'info>>,
        amount: u64,
        proof: Vec<[u8; 32]>,
    ) -> MarginfiResult {
        drift::drift_claim_bad_debt(ctx, amount, proof)
    }

    // Solend integration instructions

    /// (slow governance_admin) Add a Solend bank to the marginfi group
    pub fn lending_pool_add_bank_solend(
        ctx: Context<LendingPoolAddBankSolend>,
        bank_config: state::solend::SolendConfigCompact,
        bank_seed: u64,
    ) -> MarginfiResult {
        solend::lending_pool_add_bank_solend(ctx, bank_config, bank_seed)
    }

    /// (permissionless) Initialize a Solend obligation for a marginfi bank
    /// Requires a minimum deposit to ensure the obligation remains active
    /// * amount - minimum deposit amount (at least 10 units) in native decimals
    pub fn solend_init_obligation(
        ctx: Context<SolendInitObligation>,
        amount: u64,
    ) -> MarginfiResult {
        solend::solend_init_obligation(ctx, amount)
    }

    /// (user) Deposit into a Solend reserve through a marginfi account
    /// * amount - in the underlying token (e.g., USDC), in native decimals
    pub fn solend_deposit<'info>(
        ctx: Context<'info, SolendDeposit<'info>>,
        amount: u64,
    ) -> MarginfiResult {
        solend::solend_deposit(ctx, amount)
    }

    /// (user) Withdraw from a Solend reserve through a marginfi account
    /// * amount - in collateral tokens (cTokens), in native decimals  
    /// * if group rate limits are enabled, include the withdrawn bank's oracle group in
    ///   `remaining_accounts`
    /// * withdraw_all - withdraw entire position if true
    pub fn solend_withdraw<'info>(
        ctx: Context<'info, SolendWithdraw<'info>>,
        amount: u64,
        withdraw_all: Option<bool>,
    ) -> MarginfiResult {
        solend::solend_withdraw(ctx, amount, withdraw_all)
    }

    // Juplend integration instructions

    /// (slow governance_admin) Add a JupLend bank to the marginfi group.
    ///
    /// Remaining accounts (for oracle validation):
    /// 0. underlying oracle feed (pyth push or switchboard pull)
    /// 1. JupLend `Lending` state
    pub fn lending_pool_add_bank_juplend(
        ctx: Context<LendingPoolAddBankJuplend>,
        bank_config: state::juplend::JuplendConfigCompact,
        bank_seed: u64,
    ) -> MarginfiResult {
        juplend::lending_pool_add_bank_juplend(ctx, bank_config, bank_seed)
    }

    /// (permissionless) Initialize the bank-level JupLend position.
    ///
    /// This creates the bank's fToken ATA (owned by the bank liquidity vault authority) and
    /// performs a nominal seed deposit into JupLend, then flips the bank from `Paused` to
    /// `Operational`.
    pub fn juplend_init_position(ctx: Context<JuplendInitPosition>, amount: u64) -> MarginfiResult {
        juplend::juplend_init_position(ctx, amount)
    }

    /// (user) Deposit into a JupLend lending pool through a marginfi account.
    /// * amount - in the underlying token (e.g., USDC), in native decimals
    pub fn juplend_deposit(ctx: Context<JuplendDeposit>, amount: u64) -> MarginfiResult {
        juplend::juplend_deposit(ctx, amount)
    }

    /// (user) Withdraw from a JupLend lending pool through a marginfi account.
    /// * amount - in the underlying token (e.g., USDC), in native decimals
    /// * if group rate limits are enabled, include the withdrawn bank's oracle group in
    ///   `remaining_accounts`
    pub fn juplend_withdraw<'info>(
        ctx: Context<'info, JuplendWithdraw<'info>>,
        amount: u64,
        withdraw_all: Option<bool>,
    ) -> MarginfiResult {
        juplend::juplend_withdraw(ctx, amount, withdraw_all)
    }
}

#[cfg(not(feature = "no-entrypoint"))]
use solana_security_txt::security_txt;
#[cfg(not(feature = "no-entrypoint"))]
security_txt! {
    name: "Project 0",
    project_url: "https://app.0.xyz",
    contacts: "email:hello@0.xyz",
    policy: "https://github.com/0dotxyz/marginfi-v2/blob/main/SECURITY.md",
    preferred_languages: "en",
    source_code: "https://github.com/0dotxyz/marginfi-v2"
}
