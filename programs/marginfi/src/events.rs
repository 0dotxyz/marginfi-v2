use crate::{StakedSettingsEditConfig, StakedSettingsEditConfigFast};
use anchor_lang::prelude::*;
use marginfi_type_crate::{
    constants::ORDER_ACTIVE_TAGS,
    types::{
        BankConfigOpt, BorrowOrder, HealthCache, MarginfiAccount, OrderTriggerType, WrappedI80F48,
    },
};

// Event headers

#[derive(AnchorSerialize, AnchorDeserialize)]
pub struct GroupEventHeader {
    pub signer: Option<Pubkey>,
    pub marginfi_group: Pubkey,
}

#[derive(AnchorSerialize, AnchorDeserialize)]
pub struct AccountEventHeader {
    pub signer: Option<Pubkey>,
    pub marginfi_account: Pubkey,
    pub marginfi_account_authority: Pubkey,
    pub marginfi_group: Pubkey,
}

impl AccountEventHeader {
    /// The header of an event on `account`, which lives at `marginfi_account`.
    pub fn new(
        signer: Option<Pubkey>,
        marginfi_account: Pubkey,
        account: &MarginfiAccount,
    ) -> Self {
        Self {
            signer,
            marginfi_account,
            marginfi_account_authority: account.authority,
            marginfi_group: account.group,
        }
    }
}

// marginfi group events

#[event]
pub struct MarginfiGroupCreateEvent {
    pub header: GroupEventHeader,
}

#[event]
pub struct MarginfiGroupConfigureEvent {
    pub header: GroupEventHeader,
    pub admin: Option<Pubkey>,
    pub flags: u64,
}

#[event]
pub struct LendingPoolBankCreateEvent {
    pub header: GroupEventHeader,
    pub bank: Pubkey,
    pub mint: Pubkey,
}

#[event]
pub struct LendingPoolBankConfigureEvent {
    pub header: GroupEventHeader,
    pub bank: Pubkey,
    pub mint: Pubkey,
    pub config: BankConfigOpt,
}

#[event]
pub struct LendingPoolBankConfigureOracleEvent {
    pub header: GroupEventHeader,
    pub bank: Pubkey,
    pub oracle_setup: u8,
    pub oracle: Pubkey,
}

#[event]
pub struct LendingPoolBankSetOraclePriceEvent {
    pub header: GroupEventHeader,
    pub bank: Pubkey,
    pub price: WrappedI80F48,
}

#[event]
pub struct LendingPoolBankSetSameAssetEmodeEligibilityEvent {
    pub header: GroupEventHeader,
    pub bank: Pubkey,
    pub mint: Pubkey,
    pub enabled: bool,
}

#[event]
pub struct SetGovernanceAdminEvent {
    pub header: GroupEventHeader,
    pub previous_governance_admin: Pubkey,
    pub new_governance_admin: Pubkey,
}

#[event]
pub struct LendingPoolBankConfigureFrozenEvent {
    pub header: GroupEventHeader,
    pub bank: Pubkey,
    pub mint: Pubkey,
    pub deposit_limit: u64,
    pub borrow_limit: u64,
}

#[event]
pub struct EditStakedSettingsEvent {
    pub group: Pubkey,
    pub settings: StakedSettingsEditConfig,
}

#[event]
pub struct EditStakedSettingsFastEvent {
    pub group: Pubkey,
    pub settings: StakedSettingsEditConfigFast,
}

#[event]
pub struct LendingPoolBankAccrueInterestEvent {
    pub header: GroupEventHeader,
    pub bank: Pubkey,
    pub mint: Pubkey,
    pub delta: u64,
    pub fees_collected: f64,
    pub insurance_collected: f64,
}

#[event]
pub struct LendingPoolBankCollectFeesEvent {
    pub header: GroupEventHeader,
    pub bank: Pubkey,
    pub mint: Pubkey,
    pub group_fees_collected: f64,
    pub group_fees_outstanding: f64,
    pub insurance_fees_collected: f64,
    pub insurance_fees_outstanding: f64,
}

#[event]
pub struct LendingPoolGroupPremiumConfigureEvent {
    pub header: GroupEventHeader,
    pub collateral_tag: u16,
    pub liability_tag: u16,
    pub old_rate: u32,
    pub new_rate: u32,
}

#[event]
pub struct LendingPoolBankPremiumConfigureEvent {
    pub header: GroupEventHeader,
    pub bank: Pubkey,
    pub mint: Pubkey,
    pub premium_tag: u16,
    pub active: bool,
}

#[event]
pub struct LendingPoolPremiumFeesCollectedEvent {
    pub header: GroupEventHeader,
    pub bank: Pubkey,
    pub mint: Pubkey,
    /// Realized premium swept from the liquidity vault to the premium wallet ATA this call.
    pub premium_collected: f64,
    /// Realized premium still awaiting sweep after this call.
    pub premium_outstanding: f64,
}

#[event]
pub struct LendingPoolBankHandleBankruptcyEvent {
    pub header: AccountEventHeader,
    pub bank: Pubkey,
    pub mint: Pubkey,
    pub bad_debt: f64,
    pub covered_amount: f64,
    pub socialized_amount: f64,
    /// Uncollectable premium receivable written off with the bad debt (never socialized,
    /// never covered by insurance, never credited to the bank).
    pub premium_written_off: f64,
}

#[event]
pub struct DriftClaimBadDebtEvent {
    pub header: GroupEventHeader,
    pub bank: Pubkey,
    pub claim_mint: Pubkey,
    pub distributor: Pubkey,
    pub claim_status: Pubkey,
    pub liquidity_vault_authority: Pubkey,
    pub global_fee_wallet: Pubkey,
    pub requested_amount: u64,
    pub received_amount: u64,
    pub swept_amount: u64,
}

#[event]
pub struct LendingPoolSuperAdminWithdrawEvent {
    pub header: GroupEventHeader,
    pub bank: Pubkey,
    pub mint: Pubkey,
    pub vault_outflow_amount: u64,
}

#[event]
pub struct LendingPoolSuperAdminDepositEvent {
    pub header: GroupEventHeader,
    pub bank: Pubkey,
    pub mint: Pubkey,
    /// Amount requested in SPL transfer instruction.
    pub transfer_amount: u64,
    /// Assumed vault inflow. Token-2022 transfer fees are not handled by this instruction path.
    pub vault_inflow_amount: u64,
}

// marginfi account events

#[event]
pub struct MarginfiAccountCreateEvent {
    pub header: AccountEventHeader,
}

#[event]
pub struct LendingAccountDepositEvent {
    pub header: AccountEventHeader,
    pub bank: Pubkey,
    pub mint: Pubkey,
    pub amount: u64,
    pub share_amount: WrappedI80F48,
}

#[event]
pub struct LendingAccountRepayEvent {
    pub header: AccountEventHeader,
    pub bank: Pubkey,
    pub mint: Pubkey,
    pub amount: u64,
    pub close_balance: bool,
    pub share_amount: WrappedI80F48,
}

#[event]
pub struct LendingAccountPremiumSettledEvent {
    pub header: AccountEventHeader,
    pub bank: Pubkey,
    pub mint: Pubkey,
    /// Vault-backed premium moved into `bank.collected_premium_outstanding` by a repayment
    /// or seized-collateral liquidation credit, in native token units.
    pub premium_settled: f64,
    /// Premium receivable written off with no tokens (tokenless risk-admin repayment), in
    /// native token units.
    pub premium_written_off: f64,
    /// Premium receivable still outstanding on the balance after this settlement.
    pub premium_outstanding_remaining: f64,
}

#[event]
pub struct LendingAccountBorrowEvent {
    pub header: AccountEventHeader,
    pub bank: Pubkey,
    pub mint: Pubkey,
    pub amount: u64,
    pub share_amount: WrappedI80F48,
}

#[event]
pub struct LendingAccountWithdrawEvent {
    pub header: AccountEventHeader,
    pub bank: Pubkey,
    pub mint: Pubkey,
    pub amount: u64,
    pub close_balance: bool,
    pub share_amount: WrappedI80F48,
}

#[derive(AnchorSerialize, AnchorDeserialize)]
pub struct LiquidationBalances {
    pub liquidatee_asset_balance: f64,
    pub liquidatee_liability_balance: f64,
    pub liquidator_asset_balance: f64,
    pub liquidator_liability_balance: f64,
    pub liquidator_liability_bank_asset_balance: f64,
}

#[event]
pub struct LendingAccountLiquidateEvent {
    pub header: AccountEventHeader,
    pub liquidatee_marginfi_account: Pubkey,
    pub liquidatee_marginfi_account_authority: Pubkey,
    pub asset_bank: Pubkey,
    pub asset_mint: Pubkey,
    pub liability_bank: Pubkey,
    pub liability_mint: Pubkey,
    pub liquidatee_pre_health: f64,
    pub liquidatee_post_health: f64,
    pub pre_balances: LiquidationBalances,
    pub post_balances: LiquidationBalances,
}

#[event]
pub struct MarginfiAccountTransferToNewAccount {
    pub header: AccountEventHeader,
    pub old_account: Pubkey,
    pub old_account_authority: Pubkey,
    pub new_account_authority: Pubkey,
}

#[event]
pub struct MarginfiAccountFreezeEvent {
    pub header: AccountEventHeader,
    pub frozen: bool,
}

#[event]
pub struct MarginfiAccountPlaceOrderEvent {
    pub header: AccountEventHeader,
    pub order: Pubkey,
    pub trigger: OrderTriggerType,
    pub stop_loss: WrappedI80F48,
    pub take_profit: WrappedI80F48,
    pub tags: [u16; ORDER_ACTIVE_TAGS],
    /// Zero when the order carries no interest trigger.
    pub interest_window_seconds: u32,
    pub interest_exit_budget_seconds: u32,
    pub interest_min_negative_apr: u32,
}

#[event]
pub struct BorrowOrderPlacedEvent {
    pub header: AccountEventHeader,
    pub order: Pubkey,
    pub bank: Pubkey,
    pub amount: u64,
    /// The borrow the order took over when placed. Zero for an order with an open trigger.
    pub filled: u64,
    pub open_below_apr: u32,
    pub close_above_apr: u32,
    pub open_above_spread: u32,
    pub close_below_spread: u32,
    pub window_seconds: u32,
    pub cooldown_seconds: u32,
    pub keeper_tip: u64,
    /// Empty when the funds go to the authority's wallet.
    pub destination_banks: Vec<Pubkey>,
    /// The bank whose deposit a close sells. Default when a close repays from the destination.
    pub collateral_bank: Pubkey,
    pub max_slippage: u32,
    /// Each open is measured against all the account's health admits, less the health buffer, and
    /// sets `amount` to what the order then holds.
    pub fill_to_health: bool,
}

impl BorrowOrderPlacedEvent {
    pub fn new(header: AccountEventHeader, order_key: Pubkey, order: &BorrowOrder) -> Self {
        Self {
            header,
            order: order_key,
            bank: order.bank,
            amount: order.amount,
            filled: order.filled,
            open_below_apr: order.open_below_apr,
            close_above_apr: order.close_above_apr,
            open_above_spread: order.open_above_spread,
            close_below_spread: order.close_below_spread,
            window_seconds: order.window_seconds,
            cooldown_seconds: order.cooldown_seconds,
            keeper_tip: order.keeper_tip,
            destination_banks: order.destinations().to_vec(),
            collateral_bank: order.collateral_bank,
            max_slippage: order.max_slippage,
            fill_to_health: order.fills_to_health(),
        }
    }
}

#[event]
pub struct BorrowOrderUpdatedEvent {
    pub header: AccountEventHeader,
    pub order: Pubkey,
    pub amount: u64,
    pub open_below_apr: u32,
    pub close_above_apr: u32,
    pub open_above_spread: u32,
    pub close_below_spread: u32,
    pub window_seconds: u32,
    pub cooldown_seconds: u32,
    pub keeper_tip: u64,
    /// Empty when the funds go to the authority's wallet.
    pub destination_banks: Vec<Pubkey>,
    /// The bank whose deposit a close sells. Default when a close repays from the destination.
    pub collateral_bank: Pubkey,
    pub max_slippage: u32,
    /// Each open is measured against all the account's health admits, less the health buffer, and
    /// sets `amount` to what the order then holds.
    pub fill_to_health: bool,
}

impl BorrowOrderUpdatedEvent {
    pub fn new(header: AccountEventHeader, order_key: Pubkey, order: &BorrowOrder) -> Self {
        Self {
            header,
            order: order_key,
            amount: order.amount,
            open_below_apr: order.open_below_apr,
            close_above_apr: order.close_above_apr,
            open_above_spread: order.open_above_spread,
            close_below_spread: order.close_below_spread,
            window_seconds: order.window_seconds,
            cooldown_seconds: order.cooldown_seconds,
            keeper_tip: order.keeper_tip,
            destination_banks: order.destinations().to_vec(),
            collateral_bank: order.collateral_bank,
            max_slippage: order.max_slippage,
            fill_to_health: order.fills_to_health(),
        }
    }
}

#[event]
pub struct BorrowOrderFilledEvent {
    pub header: AccountEventHeader,
    pub order: Pubkey,
    pub bank: Pubkey,
    /// The bank the fill deposited into. Default when the funds went to the wallet.
    pub destination_bank: Pubkey,
    pub executor: Pubkey,
    /// This fill's borrowed amount, and the order's cumulative total after it.
    pub amount: u64,
    pub filled: u64,
    /// Still to borrow after this fill. Zero means the order is fully filled. For an order that
    /// fills to the account's health, the room its health left.
    pub remaining: u64,
    /// The realized borrow APR that opened the fill, the spot rate the fill left behind, and the
    /// variable-borrow premium APR the position pays on top of either.
    pub realized_apr: WrappedI80F48,
    pub spot_apr_after: WrappedI80F48,
    pub premium_apr: WrappedI80F48,
}

#[event]
pub struct BorrowOrderRepaidEvent {
    pub header: AccountEventHeader,
    pub order: Pubkey,
    pub bank: Pubkey,
    /// The bank the close withdrew from: the one holding the order's deposit, or the collateral a
    /// wallet order sold.
    pub source_bank: Pubkey,
    pub executor: Pubkey,
    /// What this close paid (principal repaid plus premium settled), and the principal the order
    /// still holds after it.
    pub amount: u64,
    pub filled: u64,
    /// The realized borrow APR that closed the position, and the variable-borrow premium APR the
    /// debt paid on top of it.
    pub realized_apr: WrappedI80F48,
    pub premium_apr: WrappedI80F48,
}

#[event]
pub struct BorrowOrderCancelledEvent {
    pub header: AccountEventHeader,
    pub order: Pubkey,
    pub filled: u64,
}

#[event]
pub struct BorrowOrderClosedEvent {
    pub header: AccountEventHeader,
    pub order: Pubkey,
    /// The borrow the order leaves on the account.
    pub filled: u64,
}

/// Emitted after end-execution checks pass. Consumers must also verify transaction success.
#[event]
pub struct MarginfiAccountExecuteOrderEvent {
    /// The signer is the executor.
    pub header: AccountEventHeader,
    pub order: Pubkey,
    /// Unix timestamp (seconds) when the order was created; 0 for legacy orders.
    pub created_at: i64,
    /// Configured slippage limit, encoded as a u32 fraction (u32::MAX = 100%).
    pub max_slippage: u32,
    /// Bank of the surviving tagged asset balance.
    pub asset_bank: Pubkey,
    /// Position shares, not token amounts or swap proceeds.
    pub asset_shares_after: WrappedI80F48,
    /// The price branch of the execution: StopLoss or TakeProfit, never Both.
    pub triggered: OrderTriggerType,
    /// The price trigger was met and the execution stayed within its cost bound.
    pub price_validated: bool,
    /// The interest trigger was met and the execution stayed within its cost bound.
    pub interest_validated: bool,
    /// Protocol-valued equity of the tagged order balances immediately before execution.
    pub equity_before_usd: WrappedI80F48,
    /// Protocol-valued equity after execution. The difference is not realized trading P/L.
    pub equity_after_usd: WrappedI80F48,
    /// Recipient of the closed accounts' lamports; these proceeds are not trading fees.
    pub closure_recipient: Pubkey,
    pub order_lamports_returned: u64,
}

#[event]
pub struct MarginfiAccountCloseOrderEvent {
    pub header: AccountEventHeader,
    pub order: Pubkey,
}

#[event]
pub struct KeeperCloseOrderEvent {
    pub header: AccountEventHeader,
    pub order: Pubkey,
}

#[event]
pub struct SetKeeperCloseFlagsEvent {
    pub header: AccountEventHeader,
    pub bank_keys: Option<Vec<Pubkey>>,
}

#[event]
pub struct MarginfiAccountPlaceRebalanceOrderEvent {
    pub header: AccountEventHeader,
    pub rebalance_order: Pubkey,
    pub mint: Pubkey,
    pub allowed_banks: Vec<Pubkey>,
    pub min_improvement: WrappedI80F48,
    pub cooldown_seconds: u64,
    pub amount: u64,
    pub keeper_tip: u64,
}

#[event]
pub struct MarginfiAccountUpdateRebalanceOrderEvent {
    pub header: AccountEventHeader,
    pub rebalance_order: Pubkey,
    pub allowed_banks: Vec<Pubkey>,
    pub min_improvement: WrappedI80F48,
    pub cooldown_seconds: u64,
    pub amount: u64,
    pub keeper_tip: u64,
}

#[event]
pub struct MarginfiAccountCloseRebalanceOrderEvent {
    pub header: AccountEventHeader,
    pub rebalance_order: Pubkey,
}

#[event]
pub struct KeeperCloseRebalanceOrderEvent {
    pub header: AccountEventHeader,
    pub rebalance_order: Pubkey,
}

#[event]
pub struct RebalanceFeePoolTopUpEvent {
    pub header: AccountEventHeader,
    pub fee_pool: Pubkey,
    pub amount: u64,
    pub new_balance: u64,
}

#[event]
pub struct RebalanceFeePoolWithdrawEvent {
    pub header: AccountEventHeader,
    pub fee_pool: Pubkey,
    pub amount: u64,
    pub new_balance: u64,
}

#[event]
pub struct RebalanceExecutedEvent {
    pub header: AccountEventHeader,
    pub rebalance_order: Pubkey,
    pub executor: Pubkey,
    pub bank_count: u8,
    pub value_moved: WrappedI80F48,
    /// Lamports escrowed into the rebalance record, released later by `settle_rebalance_tip`.
    pub tip_escrowed: u64,
}

#[event]
pub struct RebalanceTipSettledEvent {
    pub header: AccountEventHeader,
    pub rebalance_order: Pubkey,
    pub executor: Pubkey,
    /// Whether every move's destination out-yielded its source over the settlement window.
    pub realized: bool,
    /// Lamports the executor received. Nonzero without `realized` when the escrow was forfeited
    /// because the fee pool had been drained below its rent-exempt reserve.
    pub tip_paid: u64,
}

#[event]
pub struct AdminCloseAccountEvent {
    pub header: AccountEventHeader,
    pub global_fee_wallet: Pubkey,
}

#[event]
pub struct HealthPulseEvent {
    pub account: Pubkey,
    pub health_cache: HealthCache,
}

#[event]
pub struct LiquidationReceiverEvent {
    pub marginfi_account: Pubkey,
    pub liquidation_receiver: Pubkey,
    pub liquidatee_assets_seized: f64,
    pub liquidatee_liability_repaid: f64,
    pub lamps_fee_paid: u32,
}

#[event]
pub struct DeleverageEvent {
    pub marginfi_account: Pubkey,
    pub risk_admin: Pubkey,
    pub deleveragee_assets_seized: f64,
    pub deleveragee_liability_repaid: f64,
}

#[event]
pub struct LiquidationTagEvent {
    pub marginfi_account: Pubkey,
    /// 0 when the tag was cleared
    pub tagged_at: i64,
}

// Rate limit events

/// Emitted when a bank-level inflow or outflow is recorded.
/// The delegate flow admin aggregates these off-chain and
/// updates the group rate limiter via `update_group_rate_limiter`.
#[event]
pub struct RateLimitFlowEvent {
    pub group: Pubkey,
    pub bank: Pubkey,
    pub mint: Pubkey,
    /// 0 = outflow (withdraw/borrow), 1 = inflow (deposit/repay)
    pub flow_direction: u8,
    /// Amount in native tokens
    pub native_amount: u64,
    pub mint_decimals: u8,
    /// Unix timestamp when the flow was recorded
    pub current_timestamp: i64,
}

/// Emitted for deleverage-only withdraw outflows.
/// The delegate flow admin aggregates these off-chain and
/// updates the deleverage daily withdraws via `update_deleverage_withdrawals`.
#[event]
pub struct DeleverageWithdrawFlowEvent {
    pub group: Pubkey,
    pub bank: Pubkey,
    pub mint: Pubkey,
    /// Equity-denominated outflow value in USD, rounded to integer.
    pub outflow_usd: u32,
    /// Unix timestamp when the flow was recorded
    pub current_timestamp: i64,
}

/// Emitted when the per-bank oracle circuit breaker trips or escalates a halt.
#[event]
pub struct CircuitBreakerTrippedEvent {
    pub tier: u8,
    pub deviation_bps: u64,
    pub halt_started_at: i64,
    pub halt_ended_at: i64,
}

/// Admin-initiated clear via `lending_pool_clear_circuit_breaker`.
pub const CB_CLEAR_REASON_ADMIN: u8 = 0;
/// Escalation window elapsed without a re-breach.
pub const CB_CLEAR_REASON_ESCALATION_EXPIRED: u8 = 1;

/// Emitted when a halt is cleared (admin override or escalation-window expiry).
#[event]
pub struct CircuitBreakerClearedEvent {
    pub prior_tier: u8,
    /// One of the `CB_CLEAR_REASON_*` constants.
    pub reason: u8,
    pub current_timestamp: i64,
}

/// Emitted when consecutive tier-3 trips force a bank into `CircuitBroken`.
#[event]
pub struct CircuitBreakerAutoBrokenEvent {
    pub consecutive_tier3_trips: u8,
    pub current_timestamp: i64,
}
