use crate::{
    check, check_eq,
    constants::MAX_ORDER_SLIPPAGE,
    errors::MarginfiError,
    prelude::MarginfiResult,
    state::{
        bank::accrue_bank,
        marginfi_account::LendingAccountImpl,
        rate::{borrow_rate_at, rate_of},
        rebalance::{accrue_native_bank, ParsedBank},
    },
    utils::is_integration_asset_tag,
};
use anchor_lang::prelude::*;
use fixed::types::I80F48;
use marginfi_type_crate::{
    constants::{
        INTEREST_DEFAULT_EXIT_BUDGET_SECONDS, INTEREST_MAX_EXIT_BUDGET_SECONDS, ORDER_ACTIVE_TAGS,
    },
    types::{
        Balance, BalanceSide, Bank, ExecuteOrderBalanceRecord, ExecuteOrderRecord,
        InterestTriggerConfig, MarginfiAccount, MarginfiGroup, Order, OrderTrigger,
        OrderTriggerType, WrappedI80F48, MAX_EXECUTE_RECORD_BALANCES,
    },
};

pub trait OrderImpl {
    fn initialize(
        &mut self,
        marginfi_account: Pubkey,
        trigger: OrderTrigger,
        interest: Option<InterestTriggerConfig>,
        tags: [u16; ORDER_ACTIVE_TAGS],
        bump: u8,
        current_timestamp: i64,
    ) -> MarginfiResult;
}

impl OrderImpl for Order {
    fn initialize(
        &mut self,
        marginfi_account: Pubkey,
        trigger: OrderTrigger,
        interest: Option<InterestTriggerConfig>,
        tags: [u16; ORDER_ACTIVE_TAGS],
        bump: u8,
        current_timestamp: i64,
    ) -> MarginfiResult {
        self.marginfi_account = marginfi_account;
        match trigger {
            OrderTrigger::StopLoss {
                threshold,
                max_slippage,
            } => {
                self.trigger = OrderTriggerType::StopLoss;
                self.stop_loss = threshold;
                self.max_slippage = max_slippage;
                self.take_profit = WrappedI80F48::default();
                // Threshold must be > 0
                let val: I80F48 = self.stop_loss.into();
                check!(
                    val > I80F48::ZERO,
                    MarginfiError::InvalidOrderTakeProfitOrStopLoss
                );
            }
            OrderTrigger::TakeProfit {
                threshold,
                max_slippage,
            } => {
                self.trigger = OrderTriggerType::TakeProfit;
                self.take_profit = threshold;
                self.max_slippage = max_slippage;
                self.stop_loss = WrappedI80F48::default();
                // Threshold must be > 0
                let val: I80F48 = self.take_profit.into();
                check!(
                    val > I80F48::ZERO,
                    MarginfiError::InvalidOrderTakeProfitOrStopLoss
                );
            }
            OrderTrigger::Both {
                stop_loss,
                take_profit,
                max_slippage,
            } => {
                self.trigger = OrderTriggerType::Both;
                self.stop_loss = stop_loss;
                self.take_profit = take_profit;
                self.max_slippage = max_slippage;
                // Both thresholds must be > 0 && tp > sl
                let sl: I80F48 = self.stop_loss.into();
                let tp: I80F48 = self.take_profit.into();
                check!(
                    sl > I80F48::ZERO && tp > sl,
                    MarginfiError::InvalidOrderTakeProfitOrStopLoss
                );
            }
        }

        // Orders are capped at MAX_ORDER_SLIPPAGE. Stop-loss execution is also gated by maintenance
        // health. Take-profit execution is additionally bounded by ORDER_EXECUTION_MAX_FEE, which
        // usually dominates the slippage constraint at this cap,
        check!(
            self.max_slippage <= MAX_ORDER_SLIPPAGE,
            MarginfiError::SlippageTooHigh
        );

        if let Some(config) = interest {
            let exit_budget = config
                .exit_budget_seconds
                .unwrap_or(INTEREST_DEFAULT_EXIT_BUDGET_SECONDS);
            check!(
                (1..=INTEREST_MAX_EXIT_BUDGET_SECONDS).contains(&exit_budget),
                MarginfiError::OrderInterestInvalidConfig
            );
            self.interest_exit_budget_seconds = exit_budget;
            self.interest_min_negative_apr = config.min_negative_apr.unwrap_or(0);
            self.interest_flags = Order::INTEREST_TRIGGER_ENABLED;
        }

        self.tags = tags;
        self.bump = bump;
        self.created_at = current_timestamp;

        Ok(())
    }
}

/// The rates an interest order's two balances earn and cost as they stand, read once their banks
/// are accrued.
pub struct OrderRates {
    pub supply_apr: I80F48,
    pub borrow_apr: I80F48,
    pub premium_apr: I80F48,
}

/// Accrue the order's two banks and read the rate of each as it stands. `asset_block` is the asset
/// balance's bank, priced with its rewards. `health_ais` is laid out as the health check expects.
pub fn read_order_rates<'info>(
    marginfi_account: &MarginfiAccount,
    asset_block: &ParsedBank<'info>,
    health_ais: &'info [AccountInfo<'info>],
    order_tags: &[u16; ORDER_ACTIVE_TAGS],
    group_loader: &AccountLoader<'info, MarginfiGroup>,
    clock: &Clock,
) -> MarginfiResult<OrderRates> {
    let mut supply_apr: Option<I80F48> = None;
    let mut borrow_apr: Option<I80F48> = None;
    let mut premium_apr = I80F48::ZERO;

    for balance in marginfi_account
        .lending_account
        .balances
        .iter()
        .filter(|b| b.is_active() && order_tags.contains(&b.tag))
    {
        let side = balance
            .get_side()
            .ok_or_else(|| error!(MarginfiError::IllegalBalanceState))?;
        match side {
            BalanceSide::Assets => {
                let bank_ai = asset_block.loader.as_ref();
                check!(
                    *bank_ai.key == balance.bank_pk,
                    MarginfiError::InvalidBankAccount
                );
                check!(
                    bank_ai.is_writable,
                    MarginfiError::OrderInterestBankNotWritable
                );
                accrue_native_bank(asset_block, group_loader, clock)?;
                supply_apr = Some(rate_of(
                    &*asset_block.loader.load()?,
                    asset_block.oracles,
                    asset_block.token_reserve,
                    asset_block.rewards,
                    clock,
                )?);
            }
            BalanceSide::Liabilities => {
                let bank_ai = health_ais
                    .iter()
                    .find(|ai| *ai.key == balance.bank_pk)
                    .ok_or(MarginfiError::InvalidBankAccount)?;
                check!(
                    bank_ai.is_writable,
                    MarginfiError::OrderInterestBankNotWritable
                );
                let bank_al = AccountLoader::<Bank>::try_from(bank_ai)?;
                let group = group_loader.load()?;
                let is_integration = is_integration_asset_tag(bank_al.load()?.config.asset_tag);
                if !is_integration {
                    accrue_bank(&bank_al, &group, clock.unix_timestamp)?;
                }
                let bank = bank_al.load()?;
                borrow_apr = Some(borrow_rate_at(&bank, &group, 0)?);
                premium_apr = balance
                    .premium_apr(bank_ai.key, &bank)
                    .ok_or(MarginfiError::InvalidBankAccount)?;
            }
        }
    }

    Ok(OrderRates {
        supply_apr: supply_apr.ok_or(MarginfiError::LendingAccountBalanceNotFound)?,
        borrow_apr: borrow_apr.ok_or(MarginfiError::LendingAccountBalanceNotFound)?,
        premium_apr,
    })
}

pub trait ExecuteOrderRecordImpl {
    #[allow(clippy::too_many_arguments)]
    fn initialize(
        &mut self,
        order: Pubkey,
        executor: Pubkey,
        marginfi_account: &MarginfiAccount,
        order_tags: &[u16],
        order_start_health: &I80F48,
        met_conditions: u8,
        interest_carry: I80F48,
    ) -> MarginfiResult;

    fn check_health_and_verify_unchanged(
        &self,
        marginfi_account: &MarginfiAccount,
        order_tags: &[u16],
        closed_order_balances_count: usize,
        is_healthy: bool,
    ) -> MarginfiResult;
}

pub fn is_order_balance(balance: &Balance, order_tags: &[u16]) -> bool {
    balance.tag != 0 && order_tags.contains(&balance.tag)
}

impl ExecuteOrderRecordImpl for ExecuteOrderRecord {
    fn initialize(
        &mut self,
        order: Pubkey,
        executor: Pubkey,
        marginfi_account: &MarginfiAccount,
        order_tags: &[u16],
        order_start_health: &I80F48,
        met_conditions: u8,
        interest_carry: I80F48,
    ) -> MarginfiResult {
        self.order = order;
        self.executor = executor;
        self.balance_states = [ExecuteOrderBalanceRecord::default(); MAX_EXECUTE_RECORD_BALANCES];
        self.active_balance_count =
            snapshot_balances_outside(&mut self.balance_states, marginfi_account, |balance| {
                is_order_balance(balance, order_tags)
            })?;

        self.order_start_health = (*order_start_health).into();
        self.met_conditions = met_conditions;
        self.interest_carry = interest_carry.into();
        self.inactive_balance_count = marginfi_account
            .lending_account
            .balances
            .iter()
            .filter(|balance| !balance.is_active())
            .count() as u8;

        Ok(())
    }

    fn check_health_and_verify_unchanged(
        &self,
        marginfi_account: &MarginfiAccount,
        order_tags: &[u16],
        closed_order_balances_count: usize,
        is_healthy: bool,
    ) -> MarginfiResult {
        // The account must end maintenance-healthy, which in practice blocks some unhealthy or
        // near-unhealthy accounts from executing orders.
        check!(is_healthy, MarginfiError::WorseHealthPostExecution);

        let inactive_balance_count = marginfi_account
            .lending_account
            .balances
            .iter()
            .filter(|balance| !balance.is_active())
            .count();

        verify_balances_outside_unchanged(
            &self.balance_states[..self.active_balance_count as usize],
            marginfi_account,
            |balance| is_order_balance(balance, order_tags),
            MarginfiError::IllegalBalanceState,
        )?;

        // This implies that the inactive balances were also not touched.
        // This check is not strictly necessary since deposits & borrows are not allowed
        // during execution and the above has checked that the open balances are
        // still open and the same, but is left here as a sanity check.
        check_eq!(
            self.inactive_balance_count as usize + closed_order_balances_count,
            inactive_balance_count,
            MarginfiError::IllegalBalanceState
        );

        Ok(())
    }
}

/// Snapshot every non-empty active balance that is not `excluded` into `slots`, in account order.
/// Returns how many were written.
pub fn snapshot_balances_outside(
    slots: &mut [ExecuteOrderBalanceRecord],
    account: &MarginfiAccount,
    excluded: impl Fn(&Balance) -> bool,
) -> MarginfiResult<u8> {
    let mut count: u8 = 0;
    for balance in account.lending_account.balances.iter() {
        if !balance.is_active() || excluded(balance) {
            continue;
        }
        let Some(side) = balance.get_side() else {
            continue;
        };
        let slot = slots
            .get_mut(count as usize)
            .ok_or(MarginfiError::IllegalBalanceState)?;
        slot.bank = balance.bank_pk;
        slot.tag = balance.tag;
        slot.is_asset = matches!(side, BalanceSide::Assets) as u8;
        slot.shares = match side {
            BalanceSide::Assets => balance.asset_shares,
            BalanceSide::Liabilities => balance.liability_shares,
        };
        count = count.saturating_add(1);
    }
    Ok(count)
}

/// Every snapshotted balance still holds its side, order tag and shares. Any other non-empty active
/// balance that is not `excluded` reports `untracked_err`.
pub fn verify_balances_outside_unchanged(
    slots: &[ExecuteOrderBalanceRecord],
    account: &MarginfiAccount,
    excluded: impl Fn(&Balance) -> bool,
    untracked_err: MarginfiError,
) -> MarginfiResult {
    let untracked = account
        .lending_account
        .balances
        .iter()
        .filter(|b| b.is_active() && b.get_side().is_some() && !excluded(b))
        .count();
    check!(untracked == slots.len(), untracked_err);

    for rec in slots.iter() {
        let idx = account.lending_account.get_balance_index(&rec.bank)?;
        let balance = &account.lending_account.balances[idx];
        let side = balance
            .get_side()
            .ok_or(MarginfiError::IllegalBalanceState)?;
        let shares = match side {
            BalanceSide::Assets => balance.asset_shares,
            BalanceSide::Liabilities => balance.liability_shares,
        };
        check!(
            rec.is_asset == matches!(side, BalanceSide::Assets) as u8
                && rec.tag == balance.tag
                && I80F48::from(rec.shares) == I80F48::from(shares),
            MarginfiError::IllegalBalanceState
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ExecuteOrderRecordImpl;
    use crate::errors::MarginfiError;
    use anchor_lang::prelude::Pubkey;
    use bytemuck::Zeroable;
    use fixed::types::I80F48;
    use marginfi_type_crate::types::{Balance, ExecuteOrderRecord, MarginfiAccount};

    fn balance_with_bank_and_tag(bank_byte: u8, tag: u16) -> Balance {
        let mut balance = Balance::zeroed();
        balance.active = 1;
        balance.bank_pk = Pubkey::new_from_array([bank_byte; 32]);
        balance.tag = tag;
        balance.asset_shares = I80F48::from_num(1).into();
        balance.liability_shares = I80F48::ZERO.into();
        balance
    }

    // Catches an edge case in an older implementation where if the tagged banks were in slots
    // 14/15, and none of the other banks were tagged, it would fail to make a ExecuteOrderRecord.
    #[test]
    fn execute_order_record_init_allows_order_balances_sorted_last() {
        let mut account = MarginfiAccount::zeroed();
        let order_tags = [111u16, 222u16];

        let mut slot = 0usize;
        // 14 non-order balances with higher bank pubkeys (take slots 0-13 in descending order).
        for bank_byte in (3u8..=16u8).rev() {
            account.lending_account.balances[slot] = balance_with_bank_and_tag(bank_byte, 0);
            slot += 1;
        }

        // 2 order-tagged balances with lower bank pubkeys (end up in slots 14/15).
        account.lending_account.balances[slot] = balance_with_bank_and_tag(2u8, order_tags[0]);
        slot += 1;
        account.lending_account.balances[slot] = balance_with_bank_and_tag(1u8, order_tags[1]);

        let mut record = ExecuteOrderRecord::zeroed();
        let result = record.initialize(
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            &account,
            &order_tags,
            &I80F48::ZERO,
            0,
            I80F48::ZERO,
        );

        assert!(
            result.is_ok(),
            "initialize should succeed when only non-order balances are recorded"
        );
    }

    /// An active non-order slot below `EMPTY_BALANCE_THRESHOLD` is left out of the record.
    #[test]
    fn execute_order_record_ignores_an_empty_slot() {
        let mut account = MarginfiAccount::zeroed();
        let order_tags = [111u16, 222u16];
        account.lending_account.balances[0] = balance_with_bank_and_tag(1u8, order_tags[0]);
        let mut empty = balance_with_bank_and_tag(2u8, 0);
        empty.asset_shares = I80F48::from_num(0.5).into();
        account.lending_account.balances[1] = empty;

        let mut record = ExecuteOrderRecord::zeroed();
        record
            .initialize(
                Pubkey::new_unique(),
                Pubkey::new_unique(),
                &account,
                &order_tags,
                &I80F48::ZERO,
                0,
                I80F48::ZERO,
            )
            .unwrap();
        assert_eq!(record.active_balance_count, 0);
        assert!(record
            .check_health_and_verify_unchanged(&account, &order_tags, 0, true)
            .is_ok());
    }

    /// The record pins each non-order balance's tag alongside its side and shares.
    #[test]
    fn execute_order_record_rejects_a_cleared_tag() {
        let mut account = MarginfiAccount::zeroed();
        let order_tags = [111u16, 222u16];
        account.lending_account.balances[0] = balance_with_bank_and_tag(1u8, order_tags[0]);
        account.lending_account.balances[1] = balance_with_bank_and_tag(2u8, 7);

        let mut record = ExecuteOrderRecord::zeroed();
        record
            .initialize(
                Pubkey::new_unique(),
                Pubkey::new_unique(),
                &account,
                &order_tags,
                &I80F48::ZERO,
                0,
                I80F48::ZERO,
            )
            .unwrap();
        assert!(record
            .check_health_and_verify_unchanged(&account, &order_tags, 0, true)
            .is_ok());

        account.lending_account.balances[1].tag = 0;
        let err = record
            .check_health_and_verify_unchanged(&account, &order_tags, 0, true)
            .unwrap_err();
        assert_eq!(err, MarginfiError::IllegalBalanceState.into());
    }
}

#[cfg(test)]
mod interest_trigger {
    use super::OrderImpl;
    use anchor_lang::prelude::Pubkey;
    use bytemuck::Zeroable;
    use fixed::types::I80F48;
    use marginfi_type_crate::constants::{
        INTEREST_DEFAULT_EXIT_BUDGET_SECONDS, INTEREST_MAX_EXIT_BUDGET_SECONDS,
    };
    use marginfi_type_crate::types::{InterestTriggerConfig, Order, OrderTrigger};

    fn f(v: f64) -> I80F48 {
        I80F48::from_num(v)
    }

    fn config(exit_budget: Option<u32>) -> InterestTriggerConfig {
        InterestTriggerConfig {
            exit_budget_seconds: exit_budget,
            min_negative_apr: None,
        }
    }

    fn placed(interest: Option<InterestTriggerConfig>) -> crate::prelude::MarginfiResult<Order> {
        let mut order = Order::zeroed();
        order.initialize(
            Pubkey::new_unique(),
            OrderTrigger::StopLoss {
                threshold: f(100.0).into(),
                max_slippage: 0,
            },
            interest,
            [1, 2],
            0,
            0,
        )?;
        Ok(order)
    }

    #[test]
    fn initialize_defaults_the_policy_and_rejects_it_out_of_range() {
        let order = placed(Some(config(None))).unwrap();
        assert!(order.interest_trigger_enabled());
        assert_eq!(
            order.interest_exit_budget_seconds,
            INTEREST_DEFAULT_EXIT_BUDGET_SECONDS
        );

        assert!(!placed(None).unwrap().interest_trigger_enabled());

        assert!(placed(Some(config(Some(0)))).is_err());
        assert!(placed(Some(config(Some(INTEREST_MAX_EXIT_BUDGET_SECONDS)))).is_ok());
        assert!(placed(Some(config(Some(INTEREST_MAX_EXIT_BUDGET_SECONDS + 1)))).is_err());
    }
}
