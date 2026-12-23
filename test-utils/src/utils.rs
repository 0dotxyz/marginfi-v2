use anchor_lang::prelude::*;
use anchor_lang::solana_program::{program_option::COption, program_pack::Pack};
use anchor_lang::system_program;
use anchor_lang::Discriminator;
use anchor_spl::token::spl_token;
use anchor_spl::token_2022::spl_token_2022::extension::transfer_fee::MAX_FEE_BASIS_POINTS;
use marginfi::constants::SWITCHBOARD_PULL_ID;
use marginfi_type_crate::constants::{EXECUTE_ORDER_SEED, ORDER_SEED};
use marginfi_type_crate::pdas::bank_observation_keys;
use marginfi_type_crate::types::{Bank, BankConfigOpt};
use pyth_solana_receiver_sdk::{
    price_update::{FeedId, PriceFeedMessage, PriceUpdateV2, VerificationLevel},
    PYTH_PUSH_ORACLE_ID,
};
use solana_cli_output::CliAccount;
use solana_program_test::*;
use solana_sdk::account::ReadableAccount;
use solana_sdk::account::WritableAccount;
use solana_sdk::{
    account::Account, account::AccountSharedData, hash::Hash, pubkey::Pubkey, rent::Rent,
    signature::Keypair,
};
use solana_sha256_hasher::hashv;
use spl_token::state::{Account as SplAccount, AccountState, Mint as SplMint};
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use std::str::FromStr;
use std::{cell::RefCell, rc::Rc};

pub const MS_PER_SLOT: u64 = 400;
pub const RUST_LOG_DEFAULT: &str = "solana_rbpf::vm=info,\
             solana_program_runtime::stable_log=debug,\
             solana_runtime::message_processor=debug,\
             solana_runtime::system_instruction_processor=info,\
             solana_program_test=info,\
             solana_bpf_loader_program=debug";

pub async fn load_and_deserialize<T: AccountDeserialize>(
    ctx: Rc<RefCell<ProgramTestContext>>,
    address: &Pubkey,
) -> T {
    // Clone the client so we don't hold a RefCell borrow across await.
    let banks_client = ctx.borrow().banks_client.clone();
    let ai = banks_client.get_account(*address).await.unwrap().unwrap();

    T::try_deserialize(&mut ai.data.as_slice()).unwrap()
}

/// The bank's keys from `pdas::bank_observation_keys`, as read-only metas.
pub fn bank_observation_metas(bank: &Bank) -> Vec<AccountMeta> {
    bank_observation_keys(bank)
        .into_iter()
        .map(|key| AccountMeta::new_readonly(key, false))
        .collect()
}

pub async fn latest_blockhash(ctx: &Rc<RefCell<ProgramTestContext>>) -> Hash {
    let banks_client = ctx.borrow().banks_client.clone();
    banks_client.get_latest_blockhash().await.unwrap()
}

pub fn create_pyth_push_oracle_account_from_bytes(data: Vec<u8>) -> Account {
    Account {
        lamports: 1_000_000,
        data,
        owner: PYTH_PUSH_ORACLE_ID,
        executable: false,
        rent_epoch: 361,
    }
}

pub fn create_pyth_push_oracle_account(
    feed_id: FeedId,
    ui_price: f64,
    mint_decimals: i32,
    timestamp: Option<i64>,
    verification_level: VerificationLevel,
) -> Account {
    let native_price = (ui_price * 10_f64.powf(mint_decimals as f64)) as i64;

    let price_update = PriceUpdateV2 {
        write_authority: Pubkey::default(),
        verification_level,
        price_message: PriceFeedMessage {
            feed_id,
            price: native_price,
            conf: 0,
            exponent: -mint_decimals,
            publish_time: timestamp.unwrap_or_default(),
            prev_publish_time: timestamp.unwrap_or_default(),
            ema_price: native_price,
            ema_conf: 0,
        },
        posted_slot: 1,
    };

    let mut data = vec![];
    let mut account_data = vec![];

    data.extend_from_slice(PriceUpdateV2::DISCRIMINATOR);

    price_update.serialize(&mut account_data).unwrap();

    data.extend_from_slice(&account_data);

    create_pyth_push_oracle_account_from_bytes(data)
}

pub fn create_switch_pull_oracle_account_from_bytes(data: Vec<u8>) -> Account {
    Account {
        lamports: 1_000_000,
        data,
        owner: SWITCHBOARD_PULL_ID,
        executable: false,
        rent_epoch: 361,
    }
}

pub async fn create_system_account_if_missing(ctx: Rc<RefCell<ProgramTestContext>>, key: Pubkey) {
    let existing = ctx
        .borrow_mut()
        .banks_client
        .get_account(key)
        .await
        .unwrap();
    if existing.is_some() {
        return;
    }

    ctx.borrow_mut().set_account(
        &key,
        &Account {
            lamports: 1_000_000,
            data: vec![],
            owner: system_program::ID,
            executable: false,
            rent_epoch: 0,
        }
        .into(),
    );
}

pub async fn create_spl_mint_account_if_missing(
    ctx: Rc<RefCell<ProgramTestContext>>,
    mint_key: Pubkey,
    authority: Pubkey,
    supply: u64,
    decimals: u8,
) {
    let existing = ctx
        .borrow_mut()
        .banks_client
        .get_account(mint_key)
        .await
        .unwrap();
    if existing.is_some() {
        return;
    }

    let mint = SplMint {
        mint_authority: COption::Some(authority),
        supply,
        decimals,
        is_initialized: true,
        ..Default::default()
    };

    let mut data = vec![0u8; SplMint::LEN];
    SplMint::pack(mint, &mut data).unwrap();
    let rent = ctx.borrow_mut().banks_client.get_rent().await.unwrap();

    ctx.borrow_mut().set_account(
        &mint_key,
        &Account {
            lamports: rent.minimum_balance(data.len()),
            data,
            owner: spl_token::ID,
            executable: false,
            rent_epoch: 0,
        }
        .into(),
    );
}

pub async fn create_spl_token_account_if_missing(
    ctx: Rc<RefCell<ProgramTestContext>>,
    token_key: Pubkey,
    mint: Pubkey,
    owner: Pubkey,
    amount: u64,
) {
    let existing = ctx
        .borrow_mut()
        .banks_client
        .get_account(token_key)
        .await
        .unwrap();
    if existing.is_some() {
        return;
    }

    let token = SplAccount {
        mint,
        owner,
        amount,
        state: AccountState::Initialized,
        ..Default::default()
    };

    let mut data = vec![0u8; SplAccount::LEN];
    SplAccount::pack(token, &mut data).unwrap();
    let rent = ctx.borrow_mut().banks_client.get_rent().await.unwrap();

    ctx.borrow_mut().set_account(
        &token_key,
        &Account {
            lamports: rent.minimum_balance(data.len()),
            data,
            owner: spl_token::ID,
            executable: false,
            rent_epoch: 0,
        }
        .into(),
    );
}

#[macro_export]
macro_rules! assert_custom_error {
    ($error:expr, $matcher:expr) => {
        match $error {
            // direct transaction error
            solana_program_test::BanksClientError::TransactionError(
                solana_sdk::transaction::TransactionError::InstructionError(
                    _,
                    solana_sdk::instruction::InstructionError::Custom(n),
                ),
            )
            // simulation (preflight) error
            | solana_program_test::BanksClientError::SimulationError {
                err: solana_sdk::transaction::TransactionError::InstructionError(
                    _,
                    solana_sdk::instruction::InstructionError::Custom(n),
                ),
                ..
            } => {
                let expected = anchor_lang::error::ERROR_CODE_OFFSET + $matcher as u32;
                assert_eq!(n, expected);
            }
            other => panic!("expected custom error, got {:?}", other),
        }
    };
}

#[macro_export]
macro_rules! assert_anchor_error {
    ($error:expr, $matcher:expr) => {
        match $error {
            // direct transaction error
            solana_program_test::BanksClientError::TransactionError(
                solana_sdk::transaction::TransactionError::InstructionError(
                    _,
                    solana_sdk::instruction::InstructionError::Custom(n),
                ),
            )
            // simulation (preflight) failure
            | solana_program_test::BanksClientError::SimulationError {
                err: solana_sdk::transaction::TransactionError::InstructionError(
                    _,
                    solana_sdk::instruction::InstructionError::Custom(n),
                ),
                ..
            } => {
                assert_eq!(n, $matcher as u32);
            }
            other => panic!("expected anchor error {:?}, got {:?}", $matcher, other),
        }
    };
}

#[macro_export]
macro_rules! assert_program_error {
    ($error:expr, $matcher:expr) => {
        match $error {
            solana_sdk::transport::TransportError::TransactionError(
                solana_sdk::transaction::InstructionError(_, x),
            ) => {
                assert_eq!(x, $matcher)
            }
            _ => assert!(false),
        };
    };
}

#[macro_export]
macro_rules! assert_eq_noise {
    ($a:expr, $b:expr, $tolerance:expr) => {
        let diff = ($a - $b).abs();
        assert!(
            diff <= $tolerance,
            "Difference between {} and {} larger than {} tolerated",
            $a,
            $b,
            $tolerance
        )
    };

    ($a:expr, $b:expr) => {
        let tolerance = fixed_macro::types::I80F48!(0.00001);
        let diff = ($a - $b).abs();
        assert!(
            diff < tolerance,
            "Difference between {} and {} larger than {} tolerated",
            $a,
            $b,
            tolerance
        )
    };
}

#[macro_export]
macro_rules! ui_to_native {
    ($val: expr, $mint_decimals: expr) => {
        ($val * 10_u64.pow($mint_decimals as u32) as f64) as u64
    };
}

#[macro_export]
macro_rules! native {
    ($val: expr, "USDC") => {
        $val * 10_u64.pow(6)
    };

    ($val: expr, "USDC", f64) => {
        (($val) * 10_u64.pow(6) as f64) as u64
    };

    ($val: expr, "PYUSD") => {
        $val * 10_u64.pow(6)
    };

    ($val: expr, "PYUSD", f64) => {
        (($val) * 10_u64.pow(6) as f64) as u64
    };
    ($val: expr, "T22_WITH_FEE") => {
        $val * 10_u64.pow(6)
    };

    ($val: expr, "T22_WITH_FEE", f64) => {
        (($val) * 10_u64.pow(6) as f64) as u64
    };

    ($val: expr, "SOL") => {
        $val * 10_u64.pow(9)
    };

    ($val: expr, "SOL", f64) => {
        (($val) * 10_u64.pow(9) as f64) as u64
    };

    ($val: expr, "SOL_EQ") => {
        $val * 10_u64.pow(9)
    };

    ($val: expr, "SOL_EQ", f64) => {
        (($val) * 10_u64.pow(9) as f64) as u64
    };

    ($val: expr, "MNDE") => {
        $val * 10_u64.pow(9)
    };

    ($val: expr, "MNDE", f64) => {
        (($val) * 10_u64.pow(9) as f64) as u64
    };

    ($val: expr, "SOL_EQ_ISO") => {
        $val * 10_u64.pow(9)
    };

    ($val: expr, "SOL_EQ_ISO", f64) => {
        (($val) * 10_u64.pow(9) as f64) as u64
    };

    ($val: expr, "FIXED") => {
        $val * 10_u64.pow(6)
    };

    ($val: expr, "FIXED", f64) => {
        (($val) * 10_u64.pow(6) as f64) as u64
    };

    ($val: expr, "FIXED_LOW") => {
        $val * 10_u64.pow(9)
    };

    ($val: expr, "FIXED_LOW", f64) => {
        (($val) * 10_u64.pow(9) as f64) as u64
    };

    ($val: expr, $decimals: expr) => {
        $val * 10_u64.pow($decimals as u32)
    };

    ($val: expr, $decimals: expr, f64) => {
        (($val) * 10_u64.pow($decimals as u32) as f64) as u64
    };
}

#[macro_export]
macro_rules! time {
    ($val: expr) => {
        $val
    };

    ($val: expr, "s") => {
        $val
    };

    ($val: expr, "m") => {
        $val * 60
    };

    ($val: expr, "h") => {
        $val * 60 * 60
    };

    ($val: expr, "d") => {
        $val * 60 * 60 * 24
    };

    ($val: expr, "w") => {
        $val * 60 * 60 * 24 * 7
    };

    ($val: expr, "y") => {
        $val * 60 * 60 * 24 * 365
    };

    ($val: expr, "M") => {
        $val * 60 * 60 * 24 * 30
    };
}

#[macro_export]
macro_rules! f_native {
    ($val: expr) => {
        I80F48::from_num($val * 10_u64.pow(6))
    };
}

pub fn clone_keypair(keypair: &Keypair) -> Keypair {
    keypair.insecure_clone()
}

pub fn get_max_deposit_amount_pre_fee(amount: f64) -> f64 {
    amount * (1f64 + MAX_FEE_BASIS_POINTS as f64 / 10_000f64)
}

pub fn get_sufficient_collateral_for_outflow(
    target_outflow: f64,
    collateral_mint_price: f64,
    outflow_mint_price: f64,
) -> f64 {
    target_outflow * outflow_mint_price / collateral_mint_price
}

pub fn load_account_from_file(relative_path: &str) -> (Pubkey, AccountSharedData) {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push(relative_path);

    let mut f = File::open(&path).expect("file not found");
    let mut raw = String::new();
    f.read_to_string(&mut raw).expect("file not readable");

    let cli: CliAccount = serde_json::from_str(&raw).expect("invalid account format");
    let address = Pubkey::from_str(&cli.keyed_account.pubkey).unwrap();
    // CliAccount uses Solana 3 account types, while ProgramTest uses Solana 4.
    let decoded: solana_account_v3::Account = cli.keyed_account.account.decode().unwrap();
    let mut acc = AccountSharedData::from(Account {
        lamports: decoded.lamports,
        data: decoded.data,
        owner: decoded.owner,
        executable: decoded.executable,
        rent_epoch: decoded.rent_epoch,
    });

    let need = Rent::default().minimum_balance(acc.data().len());
    if acc.lamports() < need {
        acc.set_lamports(need);
    }
    (address, acc)
}

pub fn keys_sha256_hash(keys: &[Pubkey]) -> [u8; 32] {
    let mut slices: Vec<&[u8]> = keys.iter().map(|pk| pk.as_ref()).collect();
    slices.sort_unstable();
    hashv(&slices).to_bytes()
}

pub fn find_order_pda(marginfi_account: &Pubkey, bank_keys: &[Pubkey]) -> (Pubkey, u8) {
    let hash = keys_sha256_hash(bank_keys);
    Pubkey::find_program_address(
        &[ORDER_SEED.as_bytes(), marginfi_account.as_ref(), &hash],
        &marginfi::ID,
    )
}

pub fn find_execute_order_pda(order: &Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[EXECUTE_ORDER_SEED.as_bytes(), order.as_ref()],
        &marginfi::ID,
    )
}

/// Standard circuit-breaker config used across the CB tests: 5%/10%/25% deviation tiers with
/// 10m/1h/4h halt durations.
pub fn standard_cb_config() -> BankConfigOpt {
    BankConfigOpt {
        circuit_breaker_enabled: Some(true),
        cb_deviation_bps_tiers: Some([500, 1000, 2500]),
        cb_tier_durations_seconds: Some([600, 3600, 14400]),
        cb_escalation_window_mult: Some(2),
        cb_ema_alpha_bps: Some(1000),
        ..Default::default()
    }
}

/// Wrap a marginfi instruction in the mocks program's generic CPI forwarder.
pub fn marginfi_cpi_ix(
    ix: solana_sdk::instruction::Instruction,
) -> solana_sdk::instruction::Instruction {
    use anchor_lang::InstructionData;
    let mut accounts = vec![AccountMeta::new_readonly(marginfi::ID, false)];
    accounts.extend(ix.accounts);
    solana_sdk::instruction::Instruction {
        program_id: mocks::ID,
        accounts,
        data: mocks::instruction::InvokeMarginfi { data: ix.data }.data(),
    }
}
