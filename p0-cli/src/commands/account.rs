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
        let max_slippage = centi_to_u32(I80F48::from_num(max_slippage_bps as f64 / 10_000.0));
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

    /// Place a persistent order to borrow while the realized rate plus premium is under a level
    PlaceBorrowOrder {
        #[clap(long, help = "Bank to borrow from")]
        bank: String,
        #[clap(long, help = "Total to borrow across all fills, in UI units")]
        amount: f64,
        #[clap(
            long,
            help = "Borrow APR, premium included, a fill may open under, in basis points"
        )]
        open_below_apr_bps: u32,
        #[clap(
            long,
            help = "Borrow APR, premium included, over which the position is repaid from the destination bank, in basis points; omit to open only"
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
            help = "Same-mint native bank the borrowed funds are deposited into; omit for the wallet"
        )]
        destination_bank: Option<String>,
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
    },
    /// Cancel a borrow order and reclaim lamports; any borrow it opened stays on the account
    CancelBorrowOrder {
        #[clap(long)]
        order: Pubkey,
        #[clap(long, help = "Recipient of returned rent (defaults to signer)")]
        fee_recipient: Option<Pubkey>,
    },
    /// Keeper: open (fill) a borrow order in one transaction, borrowing what fits under its level
    FillBorrowOrder {
        #[clap(long)]
        order: Pubkey,
    },
    /// Keeper: close a borrow-order position, repaying the borrow bank with all the destination bank
    /// can cover
    CloseBorrowOrder {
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
            destination_bank,
        } => {
            let bank_pk = super::resolve_bank_for_group(&bank, profile.marginfi_group)?;
            let destination_pk = destination_bank
                .map(|b| super::resolve_bank_for_group(&b, profile.marginfi_group))
                .transpose()?;
            processor::marginfi_account_place_borrow_order(
                &profile,
                &config,
                bank_pk,
                amount,
                bps_to_milli(open_below_apr_bps),
                close_above_apr_bps.map(bps_to_milli),
                window_seconds,
                cooldown_seconds,
                keeper_tip,
                destination_pk,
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
        } => processor::marginfi_account_update_borrow_order(
            &profile,
            &config,
            order,
            amount,
            open_below_apr_bps.map(bps_to_milli),
            close_above_apr_bps.map(bps_to_milli),
            window_seconds,
            cooldown_seconds,
            keeper_tip,
        ),
        AccountCommand::CancelBorrowOrder {
            order,
            fee_recipient,
        } => {
            processor::marginfi_account_cancel_borrow_order(&profile, &config, order, fee_recipient)
        }
        AccountCommand::FillBorrowOrder { order } => {
            processor::marginfi_account_fill_borrow_order(&config, order)
        }
        AccountCommand::CloseBorrowOrder { order } => {
            processor::marginfi_account_close_borrow_order(&config, order)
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
