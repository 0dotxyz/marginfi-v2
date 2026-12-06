use anyhow::Result;
use clap::{Parser, ValueEnum};
use fixed::types::I80F48;
use solana_sdk::pubkey::Pubkey;
use std::path::PathBuf;

use marginfi_type_crate::types::{centi_to_u32, milli_to_u32, InterestTriggerConfig, OrderTrigger};

use crate::config::GlobalOptions;
use crate::processor;

#[derive(Clone, Copy, Debug, Parser, ValueEnum)]
pub enum OrderTriggerTypeArg {
    StopLoss,
    TakeProfit,
    Both,
}

impl OrderTriggerTypeArg {
    /// Build an `OrderTrigger` from CLI args. `max_slippage_bps` is in basis points (0-10000).
    pub fn into_order_trigger(
        self,
        stop_loss: Option<f64>,
        take_profit: Option<f64>,
        max_slippage_bps: u32,
    ) -> Result<OrderTrigger> {
        let max_slippage = bps_to_centi(max_slippage_bps);
        match self {
            OrderTriggerTypeArg::StopLoss => {
                let threshold = stop_loss.ok_or_else(|| {
                    anyhow::anyhow!("stop_loss threshold required for StopLoss trigger")
                })?;
                Ok(OrderTrigger::StopLoss {
                    threshold: I80F48::from_num(threshold).into(),
                    max_slippage,
                })
            }
            OrderTriggerTypeArg::TakeProfit => {
                let threshold = take_profit.ok_or_else(|| {
                    anyhow::anyhow!("take_profit threshold required for TakeProfit trigger")
                })?;
                Ok(OrderTrigger::TakeProfit {
                    threshold: I80F48::from_num(threshold).into(),
                    max_slippage,
                })
            }
            OrderTriggerTypeArg::Both => {
                let sl = stop_loss.ok_or_else(|| {
                    anyhow::anyhow!("stop_loss threshold required for Both trigger")
                })?;
                let tp = take_profit.ok_or_else(|| {
                    anyhow::anyhow!("take_profit threshold required for Both trigger")
                })?;
                Ok(OrderTrigger::Both {
                    stop_loss: I80F48::from_num(sl).into(),
                    take_profit: I80F48::from_num(tp).into(),
                    max_slippage,
                })
            }
        }
    }
}

/// Marginfi account operations.
#[derive(Debug, Parser)]
pub enum AccountCommand {
    /// List all marginfi accounts owned by the current authority
    List,
    /// Set the default marginfi account for this profile
    Use { account: Pubkey },
    /// Display account details and balances
    Get { account: Option<Pubkey> },
    /// Create a new marginfi account
    Create,
    /// Create a PDA-based marginfi account
    CreatePda {
        account_index: u16,
        #[clap(long)]
        third_party_id: Option<u16>,
    },
    /// Close the default marginfi account
    Close,
    /// Deposit tokens into a bank
    Deposit {
        bank: String,
        ui_amount: f64,
        #[clap(
            long = "up-to-limit",
            action,
            help = "If the requested deposit exceeds the bank's deposit limit, deposit only the remaining allowed amount instead of failing"
        )]
        deposit_up_to_limit: bool,
    },
    /// Withdraw tokens from a bank
    Withdraw {
        bank: String,
        ui_amount: f64,
        #[clap(short = 'a', long = "all")]
        withdraw_all: bool,
    },
    /// Borrow tokens from a bank
    Borrow { bank: String, ui_amount: f64 },
    /// Repay borrowed tokens
    Repay {
        bank: String,
        ui_amount: f64,
        #[clap(short = 'a', long = "all")]
        repay_all: bool,
    },
    /// Close a zero-balance position in a bank
    CloseBalance { bank: String },
    /// Transfer account authority to a new owner
    Transfer { new_authority: Pubkey },
    /// Liquidate an undercollateralized account
    Liquidate {
        #[clap(long)]
        liquidatee_marginfi_account: Pubkey,
        #[clap(long)]
        asset_bank: String,
        #[clap(long)]
        liability_bank: String,
        #[clap(long)]
        ui_asset_amount: f64,
    },
    /// Initialize the liquidation-record PDA for an account
    InitLiqRecord {
        #[clap(
            long,
            help = "Account to initialize the record for (defaults to profile default)"
        )]
        account: Option<Pubkey>,
    },
    /// Close the liquidation-record PDA and return rent to the original payer (permissionless)
    CloseLiqRecord {
        #[clap(
            long,
            help = "Account whose record is being closed (defaults to profile default)"
        )]
        account: Option<Pubkey>,
    },
    /// Run the receivership liquidation flow
    LiquidateReceivership {
        #[clap(long)]
        liquidatee_marginfi_account: Pubkey,
        #[clap(
            long,
            default_value_t = false,
            help = "Auto-add init_liq_record if missing"
        )]
        init_liq_record_if_missing: bool,
        #[clap(long, help = "JSON file with extra ixs placed between start/end")]
        extra_ixs_file: Option<PathBuf>,
    },
    /// Place a stop-loss or take-profit order
    PlaceOrder {
        #[clap(long, help = "First bank pubkey (one must be an asset balance)")]
        bank_1: String,
        #[clap(long, help = "Second bank pubkey (one must be a liability balance)")]
        bank_2: String,
        #[clap(long, value_enum)]
        trigger_type: OrderTriggerTypeArg,
        #[clap(long, help = "Stop-loss threshold (required for stop-loss / both)")]
        stop_loss: Option<f64>,
        #[clap(long, help = "Take-profit threshold (required for take-profit / both)")]
        take_profit: Option<f64>,
        #[clap(long, help = "Max slippage in basis points")]
        max_slippage_bps: u32,
        #[clap(long, help = "Also exit when the position's carry turns negative")]
        interest: bool,
        #[clap(
            long,
            help = "Seconds the realized rates are measured over (default 24h, 6h to 48h)"
        )]
        interest_window_seconds: Option<u32>,
        #[clap(
            long,
            help = "Days of carry loss the exit may cost, i.e. the exit budget (default 14)"
        )]
        interest_exit_budget_days: Option<u32>,
        #[clap(
            long,
            help = "Annual loss against the asset balance required to fire, in basis points (default: any)"
        )]
        interest_min_negative_apr_bps: Option<u32>,
    },

    /// Place a borrow order: its funds are deposited into one bank and stay there, and are repaid
    /// from it once the rate rises over the close level
    PlaceBorrowOrder {
        #[clap(long, help = "Bank to borrow from")]
        bank: String,
        #[clap(
            long,
            help = "Total to borrow across all fills, in UI units. With no open level or spread, the most of the account's existing borrow the order takes over"
        )]
        amount: f64,
        #[clap(
            long,
            help = "Borrow APR, premium included, a fill may open under, in basis points; omit for none. An order with no open level or spread takes over the account's existing borrow and only closes it"
        )]
        open_below_apr_bps: Option<u32>,
        #[clap(
            long,
            help = "Borrow APR, premium included, over which the position is repaid from the deposit, in basis points; omit for none"
        )]
        close_above_apr_bps: Option<u32>,
        #[clap(
            long,
            help = "Seconds the realized rate is measured over (default 24h, 6h to 48h)"
        )]
        window_seconds: Option<u32>,
        #[clap(long, help = "Seconds between fills (default 1h)")]
        cooldown_seconds: Option<u32>,
        #[clap(
            long,
            help = "Lamports paid to the keeper from the account's fee pool per open and per close"
        )]
        keeper_tip: Option<u64>,
        #[clap(
            long,
            help = "Also open while the bank deposited into pays this much more than the borrow costs, premium included, in basis points"
        )]
        open_above_spread_bps: Option<u32>,
        #[clap(
            long,
            help = "Also repay once the bank deposited into pays less than this over what the borrow costs, in basis points"
        )]
        close_below_spread_bps: Option<u32>,
        #[clap(
            long,
            help = "Ignore --amount and borrow all the account's health admits, less the health buffer"
        )]
        fill_to_health: bool,
        #[clap(
            long,
            help = "Same-mint bank the borrowed funds are deposited into: native, or on Kamino, Drift or JupLend"
        )]
        destination_bank: String,
    },
    /// Place a wallet borrow order: its funds go to the wallet. It borrows while the realized rate
    /// plus premium is under the open level, and repays over the close level by selling collateral
    PlaceWalletBorrowOrder {
        #[clap(long, help = "Bank to borrow from")]
        bank: String,
        #[clap(
            long,
            help = "Total to borrow across all fills, in UI units. With no open level, the most of the account's existing borrow the order takes over"
        )]
        amount: f64,
        #[clap(
            long,
            help = "Borrow APR, premium included, a fill may open under, in basis points; omit for an order that takes over the account's existing borrow and only closes it"
        )]
        open_below_apr_bps: Option<u32>,
        #[clap(
            long,
            help = "Borrow APR, premium included, over which the borrow is repaid by selling the collateral bank's deposit, in basis points; omit to leave it open"
        )]
        close_above_apr_bps: Option<u32>,
        #[clap(
            long,
            help = "Seconds the realized rate is measured over (default 24h, 6h to 48h)"
        )]
        window_seconds: Option<u32>,
        #[clap(long, help = "Seconds between fills (default 1h)")]
        cooldown_seconds: Option<u32>,
        #[clap(
            long,
            help = "Lamports paid to the keeper from the account's fee pool per open and per close"
        )]
        keeper_tip: Option<u64>,
        #[clap(
            long,
            help = "Bank whose deposit a close sells to repay (native, staked, or on Kamino, Drift or JupLend); required with a close level"
        )]
        collateral_bank: Option<String>,
        #[clap(
            long,
            help = "Most collateral a close may sell over the worth of what it repays, in basis points of that worth"
        )]
        max_slippage_bps: Option<u32>,
        #[clap(
            long,
            help = "Ignore --amount and borrow all the account's health admits, less the health buffer"
        )]
        fill_to_health: bool,
    },
    /// Place a reverse borrow order: its funds are deposited into the first bank it lists, moved to
    /// the listed bank that pays most, and repaid once the rate rises over the close level
    PlaceReverseBorrowOrder {
        #[clap(long, help = "Bank to borrow from")]
        bank: String,
        #[clap(long, help = "Total to borrow across all fills, in UI units")]
        amount: f64,
        #[clap(
            long,
            help = "Borrow APR, premium included, a fill may open under, in basis points; omit for none"
        )]
        open_below_apr_bps: Option<u32>,
        #[clap(
            long,
            help = "Borrow APR, premium included, over which the position is repaid from the deposit, in basis points; omit for none"
        )]
        close_above_apr_bps: Option<u32>,
        #[clap(
            long,
            help = "Seconds the realized rate is measured over (default 24h, 6h to 48h)"
        )]
        window_seconds: Option<u32>,
        #[clap(long, help = "Seconds between fills (default 1h)")]
        cooldown_seconds: Option<u32>,
        #[clap(
            long,
            help = "Lamports paid to the keeper from the account's fee pool per open, per close and per move of the deposit"
        )]
        keeper_tip: Option<u64>,
        #[clap(
            long,
            help = "Also open while the bank deposited into pays this much more than the borrow costs, premium included, in basis points"
        )]
        open_above_spread_bps: Option<u32>,
        #[clap(
            long,
            help = "Also repay once the bank deposited into pays less than this over what the borrow costs, in basis points"
        )]
        close_below_spread_bps: Option<u32>,
        #[clap(
            long,
            help = "Ignore --amount and borrow all the account's health admits, less the health buffer"
        )]
        fill_to_health: bool,
        #[clap(
            long,
            help = "Supply APR a listed bank must pay over the bank holding the deposit before the deposit moves to it, in basis points (default 500)"
        )]
        min_improvement_bps: Option<u32>,
        #[clap(
            long,
            help = "Seconds between moves of the deposit, also the span their rates are measured over (default 24h)"
        )]
        rebalance_cooldown_seconds: Option<u64>,
        #[clap(
            long,
            required = true,
            help = "Same-mint bank the deposit may sit in (native, or on Kamino, Drift or JupLend); repeat to list 2 to 8, the one fills deposit into first"
        )]
        destination_bank: Vec<String>,
    },
    /// Modify a live borrow order; omitted fields are left unchanged
    UpdateBorrowOrder {
        #[clap(long)]
        order: Pubkey,
        #[clap(
            long,
            help = "New total to borrow, in UI units (not below what is already filled)"
        )]
        amount: Option<f64>,
        #[clap(long)]
        open_below_apr_bps: Option<u32>,
        #[clap(long, help = "Zero removes the close side")]
        close_above_apr_bps: Option<u32>,
        #[clap(long)]
        window_seconds: Option<u32>,
        #[clap(long)]
        cooldown_seconds: Option<u32>,
        #[clap(long)]
        keeper_tip: Option<u64>,
        #[clap(long, help = "Zero removes the open spread")]
        open_above_spread_bps: Option<u32>,
        #[clap(long, help = "Zero removes the close spread")]
        close_below_spread_bps: Option<u32>,
        #[clap(
            long,
            help = "A wallet order's max slippage on a close, in basis points"
        )]
        max_slippage_bps: Option<u32>,
        #[clap(
            long,
            help = "Turn filling to the account's health on or off. While on, the amount is ignored"
        )]
        fill_to_health: Option<bool>,
        #[clap(
            long,
            help = "Bank that replaces the ones the order names; repeat for a reverse order's whole list (2 to 8). A borrow order names one bank, a wallet order its collateral bank. The bank holding the order's deposit stays listed"
        )]
        bank: Vec<String>,
    },
    /// Cancel a borrow order that holds no borrow and reclaim lamports
    CancelBorrowOrder {
        #[clap(long)]
        order: Pubkey,
        #[clap(long, help = "Recipient of returned rent (defaults to signer)")]
        fee_recipient: Option<Pubkey>,
    },
    /// Close a borrow order and reclaim lamports; its borrow and its deposit stay on the account
    /// as they are, and nothing repays the borrow afterwards
    CloseBorrowOrder {
        #[clap(long)]
        order: Pubkey,
        #[clap(long, help = "Recipient of returned rent (defaults to signer)")]
        fee_recipient: Option<Pubkey>,
    },
    /// Keeper: open (fill) a borrow order in one transaction, borrowing all its triggers admit, or
    /// its health buffer when it fills to health. Deposits into native banks only
    FillBorrowOrder {
        #[clap(long)]
        order: Pubkey,
    },
    /// Keeper: repay a borrow order's borrow once a close trigger is met, with all its deposit
    /// can cover. Withdraws from native banks only, and sells no collateral
    RepayBorrowOrder {
        #[clap(long)]
        order: Pubkey,
    },
    /// Close an existing order and reclaim lamports
    CloseOrder {
        order: Pubkey,
        #[clap(long, help = "Recipient of returned rent (defaults to signer)")]
        fee_recipient: Option<Pubkey>,
    },
    /// Keeper: close an order whose account no longer holds the relevant balances
    KeeperCloseOrder {
        #[clap(long)]
        marginfi_account: Pubkey,
        #[clap(long)]
        order: Pubkey,
        #[clap(long, help = "Recipient of returned rent (defaults to signer)")]
        fee_recipient: Option<Pubkey>,
    },
    /// Keeper: execute an order in one transaction
    ExecuteOrderKeeper {
        #[clap(long)]
        order: Pubkey,
        #[clap(long, help = "Recipient of returned rent (defaults to signer)")]
        fee_recipient: Option<Pubkey>,
        #[clap(long, help = "JSON file with extra ixs placed between start/end")]
        extra_ixs_file: Option<PathBuf>,
    },
    /// Clear keeper-close tags on balances (empty list clears all)
    SetKeeperCloseFlags {
        #[clap(long)]
        banks: Vec<Pubkey>,
    },
    /// Refresh the cached health for an account (permissionless)
    PulseHealth { account: Option<Pubkey> },
}

/// Basis points to the `milli_to_u32` encoding an APR level is stored in.
fn bps_to_milli(bps: u32) -> u32 {
    milli_to_u32(I80F48::from_num(bps as f64 / 10_000.0))
}

/// Basis points to the `centi_to_u32` encoding a max slippage is stored in.
fn bps_to_centi(bps: u32) -> u32 {
    centi_to_u32(I80F48::from_num(bps as f64 / 10_000.0))
}

pub fn dispatch(subcmd: AccountCommand, global_options: &GlobalOptions) -> Result<()> {
    let (profile, config) = super::load_profile_and_config(global_options)?;

    if !global_options.skip_confirmation {
        match subcmd {
            AccountCommand::Get { .. } | AccountCommand::List => (),
            _ => super::get_consent(&subcmd, &profile)?,
        }
    }

    match subcmd {
        AccountCommand::List => processor::marginfi_account_list(profile, &config),
        AccountCommand::Use { account } => {
            processor::marginfi_account_use(profile, &config, account)
        }
        AccountCommand::Get { account } => {
            processor::marginfi_account_get(profile, &config, account)
        }
        AccountCommand::Create => processor::marginfi_account_create(&profile, &config),
        AccountCommand::CreatePda {
            account_index,
            third_party_id,
        } => {
            processor::marginfi_account_create_pda(&profile, &config, account_index, third_party_id)
        }
        AccountCommand::Close => processor::marginfi_account_close(&profile, &config),
        AccountCommand::Deposit {
            bank,
            ui_amount,
            deposit_up_to_limit,
        } => {
            let bank_pk = super::resolve_bank_for_group(&bank, profile.marginfi_group)?;
            processor::marginfi_account_deposit(
                &profile,
                &config,
                bank_pk,
                ui_amount,
                deposit_up_to_limit.then_some(true),
            )
        }
        AccountCommand::Withdraw {
            bank,
            ui_amount,
            withdraw_all,
        } => {
            let bank_pk = super::resolve_bank_for_group(&bank, profile.marginfi_group)?;
            processor::marginfi_account_withdraw(
                &profile,
                &config,
                bank_pk,
                ui_amount,
                withdraw_all,
            )
        }
        AccountCommand::Borrow { bank, ui_amount } => {
            let bank_pk = super::resolve_bank_for_group(&bank, profile.marginfi_group)?;
            processor::marginfi_account_borrow(&profile, &config, bank_pk, ui_amount)
        }
        AccountCommand::Repay {
            bank,
            ui_amount,
            repay_all,
        } => {
            let bank_pk = super::resolve_bank_for_group(&bank, profile.marginfi_group)?;
            processor::marginfi_account_repay(&profile, &config, bank_pk, ui_amount, repay_all)
        }
        AccountCommand::CloseBalance { bank } => {
            let bank_pk = super::resolve_bank_for_group(&bank, profile.marginfi_group)?;
            processor::marginfi_account_close_balance(&profile, &config, bank_pk)
        }
        AccountCommand::Transfer { new_authority } => {
            processor::marginfi_account_transfer(&profile, &config, new_authority)
        }
        AccountCommand::Liquidate {
            asset_bank,
            liability_bank,
            liquidatee_marginfi_account,
            ui_asset_amount,
        } => {
            let asset_bank_pk = super::resolve_bank_for_group(&asset_bank, profile.marginfi_group)?;
            let liability_bank_pk =
                super::resolve_bank_for_group(&liability_bank, profile.marginfi_group)?;
            processor::marginfi_account_liquidate(
                &profile,
                &config,
                liquidatee_marginfi_account,
                asset_bank_pk,
                liability_bank_pk,
                ui_asset_amount,
            )
        }
        AccountCommand::InitLiqRecord { account } => {
            processor::marginfi_account_init_liquidation_record(&profile, &config, account)
        }
        AccountCommand::CloseLiqRecord { account } => {
            processor::marginfi_account_close_liquidation_record(&profile, &config, account)
        }
        AccountCommand::LiquidateReceivership {
            liquidatee_marginfi_account,
            init_liq_record_if_missing,
            extra_ixs_file,
        } => processor::marginfi_account_liquidate_receivership(
            &config,
            liquidatee_marginfi_account,
            init_liq_record_if_missing,
            extra_ixs_file,
        ),
        AccountCommand::PlaceOrder {
            bank_1,
            bank_2,
            trigger_type,
            stop_loss,
            take_profit,
            max_slippage_bps,
            interest,
            interest_window_seconds,
            interest_exit_budget_days,
            interest_min_negative_apr_bps,
        } => {
            let bank_1_pk = super::resolve_bank_for_group(&bank_1, profile.marginfi_group)?;
            let bank_2_pk = super::resolve_bank_for_group(&bank_2, profile.marginfi_group)?;
            let trigger =
                trigger_type.into_order_trigger(stop_loss, take_profit, max_slippage_bps)?;
            let exit_budget_seconds = interest_exit_budget_days
                .map(|days| {
                    u32::try_from(u64::from(days) * 86_400)
                        .map_err(|_| anyhow::anyhow!("interest exit budget is too large"))
                })
                .transpose()?;
            let interest = interest.then(|| InterestTriggerConfig {
                window_seconds: interest_window_seconds,
                exit_budget_seconds,
                min_negative_apr: interest_min_negative_apr_bps.map(bps_to_milli),
            });
            processor::marginfi_account_place_order(
                &profile, &config, bank_1_pk, bank_2_pk, trigger, interest,
            )
        }

        AccountCommand::PlaceBorrowOrder {
            bank,
            amount,
            open_below_apr_bps,
            close_above_apr_bps,
            window_seconds,
            cooldown_seconds,
            keeper_tip,
            open_above_spread_bps,
            close_below_spread_bps,
            fill_to_health,
            destination_bank,
        } => {
            let bank_pk = super::resolve_bank_for_group(&bank, profile.marginfi_group)?;
            let destination_pk =
                super::resolve_bank_for_group(&destination_bank, profile.marginfi_group)?;
            processor::marginfi_account_place_borrow_order(
                &profile,
                &config,
                bank_pk,
                amount,
                open_below_apr_bps.map(bps_to_milli),
                close_above_apr_bps.map(bps_to_milli),
                window_seconds,
                cooldown_seconds,
                keeper_tip,
                open_above_spread_bps.map(bps_to_milli),
                close_below_spread_bps.map(bps_to_milli),
                fill_to_health.then_some(true),
                destination_pk,
            )
        }
        AccountCommand::PlaceWalletBorrowOrder {
            bank,
            amount,
            open_below_apr_bps,
            close_above_apr_bps,
            window_seconds,
            cooldown_seconds,
            keeper_tip,
            collateral_bank,
            max_slippage_bps,
            fill_to_health,
        } => {
            let bank_pk = super::resolve_bank_for_group(&bank, profile.marginfi_group)?;
            let collateral_pk = collateral_bank
                .map(|b| super::resolve_bank_for_group(&b, profile.marginfi_group))
                .transpose()?;
            processor::marginfi_account_place_wallet_borrow_order(
                &profile,
                &config,
                bank_pk,
                amount,
                open_below_apr_bps.map(bps_to_milli),
                close_above_apr_bps.map(bps_to_milli),
                window_seconds,
                cooldown_seconds,
                keeper_tip,
                collateral_pk,
                max_slippage_bps.map(bps_to_centi),
                fill_to_health.then_some(true),
            )
        }
        AccountCommand::PlaceReverseBorrowOrder {
            bank,
            amount,
            open_below_apr_bps,
            close_above_apr_bps,
            window_seconds,
            cooldown_seconds,
            keeper_tip,
            open_above_spread_bps,
            close_below_spread_bps,
            fill_to_health,
            min_improvement_bps,
            rebalance_cooldown_seconds,
            destination_bank,
        } => {
            let bank_pk = super::resolve_bank_for_group(&bank, profile.marginfi_group)?;
            let destination_pks = destination_bank
                .iter()
                .map(|b| super::resolve_bank_for_group(b, profile.marginfi_group))
                .collect::<Result<Vec<_>>>()?;
            processor::marginfi_account_place_reverse_borrow_order(
                &profile,
                &config,
                bank_pk,
                amount,
                open_below_apr_bps.map(bps_to_milli),
                close_above_apr_bps.map(bps_to_milli),
                window_seconds,
                cooldown_seconds,
                keeper_tip,
                open_above_spread_bps.map(bps_to_milli),
                close_below_spread_bps.map(bps_to_milli),
                fill_to_health.then_some(true),
                min_improvement_bps.map(|bps| I80F48::from_num(bps) / I80F48::from_num(10_000)),
                rebalance_cooldown_seconds,
                destination_pks,
            )
        }
        AccountCommand::UpdateBorrowOrder {
            order,
            amount,
            open_below_apr_bps,
            close_above_apr_bps,
            window_seconds,
            cooldown_seconds,
            keeper_tip,
            open_above_spread_bps,
            close_below_spread_bps,
            max_slippage_bps,
            fill_to_health,
            bank,
        } => {
            let bank_pks = bank
                .iter()
                .map(|b| super::resolve_bank_for_group(b, profile.marginfi_group))
                .collect::<Result<Vec<_>>>()?;
            processor::marginfi_account_update_borrow_order(
                &profile,
                &config,
                order,
                amount,
                open_below_apr_bps.map(bps_to_milli),
                close_above_apr_bps.map(bps_to_milli),
                window_seconds,
                cooldown_seconds,
                keeper_tip,
                open_above_spread_bps.map(bps_to_milli),
                close_below_spread_bps.map(bps_to_milli),
                max_slippage_bps.map(bps_to_centi),
                fill_to_health,
                bank_pks,
            )
        }
        AccountCommand::CancelBorrowOrder {
            order,
            fee_recipient,
        } => processor::marginfi_account_remove_borrow_order(
            &profile,
            &config,
            order,
            fee_recipient,
            true,
        ),
        AccountCommand::CloseBorrowOrder {
            order,
            fee_recipient,
        } => processor::marginfi_account_remove_borrow_order(
            &profile,
            &config,
            order,
            fee_recipient,
            false,
        ),
        AccountCommand::FillBorrowOrder { order } => {
            processor::marginfi_account_fill_borrow_order(&config, order)
        }
        AccountCommand::RepayBorrowOrder { order } => {
            processor::marginfi_account_repay_borrow_order(&config, order)
        }
        AccountCommand::CloseOrder {
            order,
            fee_recipient,
        } => processor::marginfi_account_close_order(&profile, &config, order, fee_recipient),
        AccountCommand::KeeperCloseOrder {
            marginfi_account,
            order,
            fee_recipient,
        } => processor::marginfi_account_keeper_close_order(
            &config,
            marginfi_account,
            order,
            fee_recipient,
        ),
        AccountCommand::ExecuteOrderKeeper {
            order,
            fee_recipient,
            extra_ixs_file,
        } => processor::marginfi_account_keeper_execute_order(
            &config,
            order,
            fee_recipient,
            extra_ixs_file,
        ),
        AccountCommand::SetKeeperCloseFlags { banks } => {
            let bank_keys_opt = if banks.is_empty() { None } else { Some(banks) };
            processor::marginfi_account_set_keeper_close_flags(&profile, &config, bank_keys_opt)
        }
        AccountCommand::PulseHealth { account } => {
            processor::marginfi_account_pulse_health(&profile, &config, account)
        }
    }?;

    Ok(())
}
