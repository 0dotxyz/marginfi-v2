use anchor_lang::{
    solana_program::{program_option::COption, program_pack::Pack, system_instruction},
    system_program, AnchorDeserialize, AnchorSerialize, Discriminator, InstructionData,
    ToAccountMetas,
};
use anchor_spl::token::spl_token::{self, native_mint, state::Mint};
use base64::Engine;
use fixed::types::I80F48;
use fixtures::{
    assert_custom_error, bank::BankFixture, marginfi_account::MarginfiAccountFixture, prelude::*,
};
use marginfi::{
    events::{SettleUnwindEvent, UnwindLstEvent},
    prelude::MarginfiError,
};
use marginfi_type_crate::{
    constants::{PREMIUM_ACTIVE, UNWIND_CONFIG_SEED, UNWIND_RECORD_SEED},
    types::{
        Bank, BankConfigOpt, BankOperationalState, BankVaultType, MarginfiAccount, OracleSetup,
        UnwindConfig, UnwindRecord,
    },
};
use pretty_assertions::assert_eq;
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_program_test::{tokio, BanksClientError, BanksTransactionResultWithMetadata};
use solana_sdk::{
    account::Account,
    instruction::{AccountMeta, Instruction, InstructionError},
    native_token::LAMPORTS_PER_SOL,
    pubkey::Pubkey,
    signature::{Keypair, Signer},
    sysvar::{self, epoch_schedule::EpochSchedule},
    transaction::{Transaction, TransactionError},
};
use solana_stake_interface::{
    program::ID as STAKE_PROGRAM_ID,
    stake_flags::StakeFlags,
    state::{Authorized, Meta, Stake, StakeStateV2},
};
use spl_stake_pool::state::{
    AccountType, Fee, StakePool, StakeStatus, ValidatorList, ValidatorStakeInfo,
};
use test_case::test_case;

/// Max serialized transaction size.
const PACKET_DATA_SIZE: usize = 1_232;
const POOL_TOKEN_SUPPLY: u64 = 1_000 * LAMPORTS_PER_SOL;
const LST_DEPOSIT: f64 = 100.0;
const SOL_DEBT: f64 = 10.0;
const LIQUIDITY: BankVaultType = BankVaultType::Liquidity;

struct PoolAccounts {
    stake_pool: Pubkey,
    validator_list: Pubkey,
    withdraw_authority: Pubkey,
    source_stake: Pubkey,
    manager_fee: Pubkey,
}

struct Setup {
    test_f: TestFixture,
    sol_bank: BankFixture,
    user: MarginfiAccountFixture,
    pool: PoolAccounts,
}

impl Setup {
    fn lst_bank(&self) -> &BankFixture {
        self.test_f.get_bank(&BankMint::SolEquivalent)
    }
}

fn config_pda(sol_bank: Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[UNWIND_CONFIG_SEED.as_bytes(), sol_bank.as_ref()],
        &marginfi::ID,
    )
    .0
}

fn record_pda(stake_account: Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[UNWIND_RECORD_SEED.as_bytes(), stake_account.as_ref()],
        &marginfi::ID,
    )
    .0
}

/// Sends `ixs` with `signers[0]` as the fee payer; returns the metadata and serialized tx size.
async fn send(
    test_f: &TestFixture,
    ixs: &[Instruction],
    signers: &[&Keypair],
) -> Result<(BanksTransactionResultWithMetadata, usize), BanksClientError> {
    let blockhash = test_f.get_latest_blockhash().await;
    let tx =
        Transaction::new_signed_with_payer(ixs, Some(&signers[0].pubkey()), signers, blockhash);
    let size = bincode::serialize(&tx).unwrap().len();
    let client = test_f.context.borrow().banks_client.clone();
    let res = client.process_transaction_with_metadata(tx).await?;
    if let Err(err) = res.result.clone() {
        for log in &res.metadata.as_ref().unwrap().log_messages {
            eprintln!("{log}");
        }
        return Err(BanksClientError::TransactionError(err));
    }
    Ok((res, size))
}

async fn lamports(test_f: &TestFixture, key: Pubkey) -> u64 {
    test_f
        .try_load(&key)
        .await
        .unwrap()
        .map_or(0, |a| a.lamports)
}

/// `after`'s share value is `before`'s plus `surplus` spread over the asset shares.
fn assert_share_value_gain(before: &Bank, after: &Bank, surplus: u64) {
    let gain = (I80F48::from(after.asset_share_value) - I80F48::from(before.asset_share_value))
        * I80F48::from(after.total_asset_shares);
    assert!((gain - I80F48::from_num(surplus)).abs() <= I80F48::ONE);
}

async fn patch_bank(test_f: &TestFixture, key: Pubkey, f: impl FnOnce(&mut Bank)) {
    let mut account = test_f.try_load(&key).await.unwrap().unwrap();
    f(bytemuck::from_bytes_mut(&mut account.data[8..]));
    test_f
        .context
        .borrow_mut()
        .set_account(&key, &account.into());
}

fn config_ix(
    test_f: &TestFixture,
    sol_bank: Pubkey,
    admin: Pubkey,
    init: bool,
    fee_multiplier_bps: u32,
    max_pending_unwind_bps: u32,
    min_unwind_lamports: u64,
) -> Instruction {
    let (group, unwind_config) = (test_f.marginfi_group.key, config_pda(sol_bank));
    let (accounts, data) = if init {
        (
            marginfi::accounts::InitBankUnwind {
                group,
                admin,
                sol_bank,
                unwind_config,
                system_program: system_program::ID,
                instruction_sysvar: sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            marginfi::instruction::InitBankUnwind {
                fee_multiplier_bps,
                max_pending_unwind_bps,
                min_unwind_lamports,
            }
            .data(),
        )
    } else {
        (
            marginfi::accounts::ConfigureBankUnwind {
                group,
                admin,
                sol_bank,
                unwind_config,
                instruction_sysvar: sysvar::instructions::ID,
            }
            .to_account_metas(Some(true)),
            marginfi::instruction::ConfigureBankUnwind {
                fee_multiplier_bps,
                max_pending_unwind_bps,
                min_unwind_lamports,
            }
            .data(),
        )
    };
    Instruction {
        program_id: marginfi::ID,
        accounts,
        data,
    }
}

fn unwind_ix(s: &Setup, stake_account: Pubkey, max_lst_in: u64) -> Instruction {
    let payer = s.test_f.payer();
    let lst = s.lst_bank();
    let mut accounts = marginfi::accounts::UnwindLst {
        group: s.test_f.marginfi_group.key,
        marginfi_account: s.user.key,
        authority: payer,
        payer,
        lst_bank: lst.key,
        sol_bank: s.sol_bank.key,
        lst_liquidity_vault: lst.get_vault(LIQUIDITY).0,
        lst_liquidity_vault_authority: lst.get_vault_authority(LIQUIDITY).0,
        sol_liquidity_vault_authority: s.sol_bank.get_vault_authority(LIQUIDITY).0,
        unwind_config: config_pda(s.sol_bank.key),
        unwind_record: record_pda(stake_account),
        unwind_stake_account: stake_account,
        stake_pool: s.pool.stake_pool,
        validator_list: s.pool.validator_list,
        pool_withdraw_authority: s.pool.withdraw_authority,
        pool_source_stake_account: s.pool.source_stake,
        manager_fee_account: s.pool.manager_fee,
        pool_mint: lst.mint.key,
        stake_pool_program: spl_stake_pool::id(),
        stake_program: STAKE_PROGRAM_ID,
        token_program: spl_token::ID,
        system_program: system_program::ID,
        clock: sysvar::clock::ID,
    }
    .to_account_metas(Some(true));
    // Health check: the remaining LST balance (PythLST oracle = SOL feed + stake pool).
    accounts.extend(
        [lst.key, PYTH_SOL_FEED, s.pool.stake_pool].map(|k| AccountMeta::new_readonly(k, false)),
    );
    Instruction {
        program_id: marginfi::ID,
        accounts,
        data: marginfi::instruction::UnwindLst { max_lst_in }.data(),
    }
}

fn settle_ix(s: &Setup, stake_account: Pubkey, rent_recipient: Pubkey) -> Instruction {
    Instruction {
        program_id: marginfi::ID,
        accounts: marginfi::accounts::SettleUnwind {
            group: s.test_f.marginfi_group.key,
            sol_bank: s.sol_bank.key,
            unwind_record: record_pda(stake_account),
            stake_account,
            rent_recipient,
            liquidity_vault: s.sol_bank.get_vault(LIQUIDITY).0,
            liquidity_vault_authority: s.sol_bank.get_vault_authority(LIQUIDITY).0,
            stake_program: STAKE_PROGRAM_ID,
            clock: sysvar::clock::ID,
            stake_history: solana_stake_interface::sysvar::stake_history::ID,
            token_program: spl_token::ID,
        }
        .to_account_metas(Some(true)),
        data: marginfi::instruction::SettleUnwind {}.data(),
    }
}

async fn try_unwind(
    s: &Setup,
    max_lst_in: u64,
) -> Result<(Keypair, BanksTransactionResultWithMetadata, usize), BanksClientError> {
    let stake = Keypair::new();
    let ixs = [
        ComputeBudgetInstruction::set_compute_unit_limit(1_400_000),
        unwind_ix(s, stake.pubkey(), max_lst_in),
    ];
    let (res, size) = send(&s.test_f, &ixs, &[&s.test_f.payer_keypair(), &stake]).await?;
    Ok((stake, res, size))
}

async fn add_native_sol_bank(test_f: &TestFixture) -> BankFixture {
    let mut data = vec![0; Mint::LEN];
    let mint = Mint {
        mint_authority: COption::None,
        supply: 0,
        decimals: 9,
        is_initialized: true,
        freeze_authority: COption::None,
    };
    Mint::pack(mint, &mut data).unwrap();
    let account = Account {
        lamports: test_f.get_minimum_rent_for_size(Mint::LEN).await,
        data,
        owner: spl_token::ID,
        executable: false,
        rent_epoch: 0,
    };
    test_f
        .context
        .borrow_mut()
        .set_account(&native_mint::ID, &account.into());
    let mint = MintFixture::from_existing(test_f.context.clone(), native_mint::ID).await;

    let mut config = test_f.get_bank(&BankMint::Sol).load().await.config;
    config.oracle_setup = OracleSetup::Fixed;
    test_f
        .marginfi_group
        .try_lending_pool_add_bank(&mint, None, config, Some(I80F48::from_num(10)))
        .await
        .unwrap()
}

fn program_account(owner: Pubkey, lamports: u64, mut data: Vec<u8>, len: usize) -> Account {
    data.resize(len.max(data.len()), 0);
    Account {
        lamports,
        data,
        owner,
        executable: false,
        rent_epoch: 0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PoolKind {
    /// 1:1 exchange rate, no withdrawal fee: LST amounts equal lamport amounts.
    Par,
    /// 1.15 lamports per pool token and a 0.1% withdrawal fee paid to the manager.
    Realistic,
    /// No validators: the redemption splits undelegated stake off the reserve.
    Reserve,
}

/// Installs an SPL stake pool whose pool mint is the `SolEquivalent` bank's mint (whose whole
/// supply must already be minted), and makes that bank a PythLST bank on it.
async fn install_stake_pool(test_f: &TestFixture, kind: PoolKind) -> PoolAccounts {
    let lst = test_f.get_bank(&BankMint::SolEquivalent);
    let clock = test_f.get_clock().await;
    let stake_rent = test_f
        .get_minimum_rent_for_size(StakeStateV2::size_of())
        .await;
    let (stake_pool, validator_list, reserve, vote) = (
        Pubkey::new_unique(),
        Pubkey::new_unique(),
        Pubkey::new_unique(),
        Pubkey::new_unique(),
    );
    let (withdraw_authority, withdraw_bump) =
        Pubkey::find_program_address(&[stake_pool.as_ref(), b"withdraw"], &spl_stake_pool::id());
    let manager_fee = lst.mint.create_empty_token_account().await.key;

    let (total_lamports, fee_numerator) = match kind {
        PoolKind::Realistic => (POOL_TOKEN_SUPPLY * 115 / 100, 1),
        _ => (POOL_TOKEN_SUPPLY, 0),
    };
    let pool = StakePool {
        account_type: AccountType::StakePool,
        manager: test_f.payer(),
        stake_withdraw_bump_seed: withdraw_bump,
        validator_list,
        reserve_stake: reserve,
        pool_mint: lst.mint.key,
        manager_fee_account: manager_fee,
        token_program_id: spl_token::ID,
        total_lamports,
        pool_token_supply: POOL_TOKEN_SUPPLY,
        last_update_epoch: clock.epoch,
        stake_withdrawal_fee: Fee {
            numerator: fee_numerator,
            denominator: 1_000,
        },
        ..StakePool::default()
    };

    #[allow(deprecated)] // the stake program still reads the legacy `rent_exempt_reserve`
    let meta = Meta {
        rent_exempt_reserve: stake_rent,
        authorized: Authorized {
            staker: withdraw_authority,
            withdrawer: withdraw_authority,
        },
        ..Meta::default()
    };
    let mut list = ValidatorList::new(1);
    let (source_stake, source_state) = if kind == PoolKind::Reserve {
        (reserve, StakeStateV2::Initialized(meta))
    } else {
        list.validators.push(ValidatorStakeInfo {
            active_stake_lamports: total_lamports.into(),
            last_update_epoch: clock.epoch.into(),
            status: StakeStatus::Active.into(),
            vote_account_address: vote,
            ..ValidatorStakeInfo::default()
        });
        let mut stake = Stake::default();
        stake.delegation.voter_pubkey = vote;
        stake.delegation.stake = total_lamports;
        // Bootstrap (always active) stake: the test starts in epoch 0, so nothing else is active.
        stake.delegation.activation_epoch = u64::MAX;
        stake.delegation.deactivation_epoch = u64::MAX;
        let (address, _) = spl_stake_pool::find_stake_program_address(
            &spl_stake_pool::id(),
            &vote,
            &stake_pool,
            None,
        );
        (
            address,
            StakeStateV2::Stake(meta, stake, StakeFlags::empty()),
        )
    };

    let pool_data = borsh::to_vec(&pool).unwrap();
    let list_data = borsh::to_vec(&list).unwrap();
    let accounts = [
        (
            stake_pool,
            program_account(spl_stake_pool::id(), LAMPORTS_PER_SOL, pool_data, 0),
        ),
        (
            validator_list,
            program_account(spl_stake_pool::id(), LAMPORTS_PER_SOL, list_data, 0),
        ),
        (
            source_stake,
            program_account(
                STAKE_PROGRAM_ID,
                total_lamports + stake_rent,
                borsh::to_vec(&source_state).unwrap(),
                StakeStateV2::size_of(),
            ),
        ),
    ];
    for (key, account) in accounts {
        test_f
            .context
            .borrow_mut()
            .set_account(&key, &account.into());
    }

    // The pool's withdraw authority mints and burns the LST.
    let mut mint_account = test_f.try_load(&lst.mint.key).await.unwrap().unwrap();
    let mut mint = Mint::unpack(&mint_account.data).unwrap();
    assert_eq!(mint.supply, POOL_TOKEN_SUPPLY);
    mint.mint_authority = COption::Some(withdraw_authority);
    Mint::pack(mint, &mut mint_account.data).unwrap();
    test_f
        .context
        .borrow_mut()
        .set_account(&lst.mint.key, &mint_account.into());

    patch_bank(test_f, lst.key, |bank| {
        bank.config.oracle_setup = OracleSetup::PythLST;
        bank.config.oracle_keys[0] = PYTH_SOL_FEED;
        bank.config.oracle_keys[1] = stake_pool;
    })
    .await;
    test_f
        .set_pyth_oracle_timestamp(PYTH_SOL_FEED, clock.unix_timestamp)
        .await;

    PoolAccounts {
        stake_pool,
        validator_list,
        withdraw_authority,
        source_stake,
        manager_fee,
    }
}

/// A 1000 SOL lender, and a user with an LST (or USDC) deposit and optionally a 10 SOL debt.
async fn setup(
    kind: PoolKind,
    min_unwind_lamports: u64,
    cap_bps: u32,
    lst_deposit: bool,
    sol_debt: f64,
) -> Setup {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let sol_bank = add_native_sol_bank(&test_f).await;
    let lst = test_f.get_bank(&BankMint::SolEquivalent);
    // Mint the LST supply before the pool takes over the mint authority.
    let lst_wallet = lst
        .mint
        .create_token_account_and_mint_to(POOL_TOKEN_SUPPLY as f64 / LAMPORTS_PER_SOL as f64)
        .await;
    let pool = install_stake_pool(&test_f, kind).await;

    let lender = test_f.create_marginfi_account().await;
    let lender_wallet = sol_bank.mint.create_token_account_and_mint_to(1_000).await;
    lender
        .try_bank_deposit(lender_wallet.key, &sol_bank, 1_000, None)
        .await
        .unwrap();

    let user = test_f.create_marginfi_account().await;
    if lst_deposit {
        user.try_bank_deposit(lst_wallet.key, lst, LST_DEPOSIT, None)
            .await
            .unwrap();
    } else {
        let usdc_wallet = test_f
            .usdc_mint
            .create_token_account_and_mint_to(2_000)
            .await;
        user.try_bank_deposit(
            usdc_wallet.key,
            test_f.get_bank(&BankMint::Usdc),
            2_000,
            None,
        )
        .await
        .unwrap();
    }
    if sol_debt > 0.0 {
        let destination = sol_bank.mint.create_empty_token_account().await;
        user.try_bank_borrow(destination.key, &sol_bank, sol_debt)
            .await
            .unwrap();
    }

    let admin = test_f.payer_keypair();
    let ix = config_ix(
        &test_f,
        sol_bank.key,
        admin.pubkey(),
        true,
        10_000,
        cap_bps,
        min_unwind_lamports,
    );
    send(&test_f, &[ix], &[&admin]).await.unwrap();

    Setup {
        test_f,
        sol_bank,
        user,
        pool,
    }
}

fn find_event<E: AnchorDeserialize + Discriminator>(logs: &[String]) -> E {
    logs.iter()
        .filter_map(|line| line.strip_prefix("Program data: "))
        .map(|data| {
            base64::engine::general_purpose::STANDARD
                .decode(data)
                .unwrap()
        })
        .find_map(|data| E::deserialize(&mut data.strip_prefix(E::DISCRIMINATOR)?).ok())
        .expect("event")
}

#[test_case(PoolKind::Par)]
#[test_case(PoolKind::Realistic)]
#[test_case(PoolKind::Reserve)]
#[tokio::test]
async fn unwind_lst_then_settle(kind: PoolKind) -> anyhow::Result<()> {
    let s = setup(kind, LAMPORTS_PER_SOL, 3_000, true, SOL_DEBT).await;
    let test_f = &s.test_f;
    let ctx = || test_f.context.clone();
    let lst = s.lst_bank();
    let payer = test_f.payer_keypair();
    let lst_vault = lst.get_vault(LIQUIDITY).0;
    let sol_vault = s.sol_bank.get_vault(LIQUIDITY).0;

    let user_before = s.user.load().await;
    let sol_bank_before = s.sol_bank.load().await;
    let lst_bank_before = lst.load().await;
    let lst_vault_before = balance_of(ctx(), lst_vault).await;
    let manager_fee_before = balance_of(ctx(), s.pool.manager_fee).await;
    let lst_shares_before = I80F48::from(
        user_before
            .lending_account
            .get_balance(&lst.key)
            .unwrap()
            .asset_shares,
    );
    let expected_debt = (I80F48::from(
        user_before
            .lending_account
            .get_balance(&s.sol_bank.key)
            .unwrap()
            .liability_shares,
    ) * I80F48::from(sol_bank_before.liability_share_value))
    .ceil()
    .to_num::<u64>();

    let (stake, res, tx_size) = try_unwind(&s, u64::MAX).await?;
    let metadata = res.metadata.unwrap();
    println!(
        "{kind:?} unwind_lst: {} CU, {tx_size}/{PACKET_DATA_SIZE} tx bytes",
        metadata.compute_units_consumed
    );
    assert!(tx_size <= PACKET_DATA_SIZE);
    let event: UnwindLstEvent = find_event(&metadata.log_messages);
    let fee_lst = event.unwind_fee_lst;
    let pool_tokens_in = event.lst_debited_total - fee_lst;
    println!(
        "{kind:?} debt {} lamports, fee {} lamports / {fee_lst} LST, pool_tokens_in \
         {pool_tokens_in}, pool withdrawal fee {} LST",
        event.debt_repaid_lamports, event.unwind_fee_lamports, event.pool_withdrawal_fee_lst
    );

    assert_eq!(event.debt_repaid_lamports, expected_debt);
    assert!(event.unwind_fee_lamports > 0);
    match kind {
        PoolKind::Realistic => assert!(event.pool_withdrawal_fee_lst > 0),
        _ => {
            assert_eq!(pool_tokens_in, expected_debt);
            assert_eq!(fee_lst, event.unwind_fee_lamports);
            assert_eq!(event.pool_withdrawal_fee_lst, 0);
        }
    }

    let user_after = s.user.load().await;
    let sol_bank_after = s.sol_bank.load().await;
    let lst_bank_after = lst.load().await;
    assert!(user_after
        .lending_account
        .get_balance(&s.sol_bank.key)
        .is_none());
    let lst_shares_after = I80F48::from(
        user_after
            .lending_account
            .get_balance(&lst.key)
            .unwrap()
            .asset_shares,
    );
    let lst_debited =
        (lst_shares_before - lst_shares_after) * I80F48::from(lst_bank_after.asset_share_value);
    assert_eq!(lst_debited, I80F48::from_num(pool_tokens_in + fee_lst));
    assert_eq!(
        I80F48::from(lst_bank_after.collected_program_fees_outstanding)
            - I80F48::from(lst_bank_before.collected_program_fees_outstanding),
        I80F48::from_num(fee_lst)
    );
    // The redemption takes `pool_tokens_in` (burned, plus the pool's fee to its manager); the
    // unwind fee stays in the vault.
    assert_eq!(
        lst_vault_before - balance_of(ctx(), lst_vault).await,
        pool_tokens_in
    );
    assert_eq!(
        balance_of(ctx(), s.pool.manager_fee).await - manager_fee_before,
        event.pool_withdrawal_fee_lst
    );
    assert_eq!(
        I80F48::from(sol_bank_after.total_liability_shares),
        I80F48::ZERO
    );
    assert_eq!(sol_bank_after.pending_unwind_lamports, expected_debt);

    let record_key = record_pda(stake.pubkey());
    let record: UnwindRecord = test_f.load_and_deserialize(&record_key).await;
    let stake_rent = test_f
        .get_minimum_rent_for_size(StakeStateV2::size_of())
        .await;
    assert_eq!(record.sol_bank, s.sol_bank.key);
    assert_eq!(record.rent_recipient, payer.pubkey());
    assert_eq!(record.principal_lamports, expected_debt);
    assert_eq!(record.stake_rent_prefund_lamports, stake_rent);

    let stake_data = test_f.try_load(&stake.pubkey()).await?.unwrap().data;
    let stake_state = solana_borsh::v1::try_from_slice_unchecked::<StakeStateV2>(&stake_data)?;
    if kind == PoolKind::Reserve {
        // Undelegated reserve stake needs no deactivation and settles in the same epoch.
        assert!(matches!(stake_state, StakeStateV2::Initialized(_)));
    } else {
        let epoch = test_f.get_clock().await.epoch;
        let StakeStateV2::Stake(_, delegated, _) = stake_state else {
            panic!("expected delegated stake, got {stake_state:?}");
        };
        assert_eq!(delegated.delegation.deactivation_epoch, epoch);

        // Still deactivating: the Stake program refuses to withdraw more than is withdrawable.
        let ix = settle_ix(&s, stake.pubkey(), payer.pubkey());
        let err = send(test_f, &[ix], &[&payer]).await.unwrap_err();
        assert!(matches!(
            err,
            BanksClientError::TransactionError(TransactionError::InstructionError(
                0,
                InstructionError::InsufficientFunds
            ))
        ));

        // The last slot of the next epoch: stake is inactive, and epoch-rewards distribution
        // (which blocks stake withdrawals) has finished.
        let client = test_f.context.borrow().banks_client.clone();
        let epoch_schedule: EpochSchedule = client.get_sysvar().await?;
        test_f
            .context
            .borrow_mut()
            .warp_to_slot(epoch_schedule.get_last_slot_in_epoch(epoch + 1))?;
    }

    let ix = settle_ix(&s, stake.pubkey(), Pubkey::new_unique());
    let err = send(test_f, &[ix], &[&payer]).await.unwrap_err();
    assert_custom_error!(err, MarginfiError::Unauthorized);

    // Settle is permissionless: a third party pays the fee, the rent goes back to the payer.
    let cranker = Keypair::new();
    let fund = system_instruction::transfer(&payer.pubkey(), &cranker.pubkey(), LAMPORTS_PER_SOL);
    send(test_f, &[fund], &[&payer]).await?;
    let payer_before = lamports(test_f, payer.pubkey()).await;
    let record_rent = lamports(test_f, record_key).await;
    let stake_lamports = lamports(test_f, stake.pubkey()).await;
    let vault_before = balance_of(ctx(), sol_vault).await;
    let sol_bank_before_settle = s.sol_bank.load().await;

    let ix = settle_ix(&s, stake.pubkey(), payer.pubkey());
    let (res, _) = send(test_f, &[ix], &[&cranker]).await?;

    let vault_gain = balance_of(ctx(), sol_vault).await - vault_before;
    println!("{kind:?} settled {vault_gain} lamports");
    assert_eq!(vault_gain, stake_lamports - stake_rent);
    assert!(vault_gain >= expected_debt);
    let settled: SettleUnwindEvent = find_event(&res.metadata.unwrap().log_messages);
    assert_eq!(settled.sol_bank, s.sol_bank.key);
    assert_eq!(settled.stake_account, stake.pubkey());
    assert_eq!(settled.principal_lamports, expected_debt);
    assert_eq!(settled.received_lamports, vault_gain);
    assert_eq!(
        lamports(test_f, payer.pubkey()).await - payer_before,
        record_rent + stake_rent
    );
    // The stake rewards go to depositors' share value.
    let sol_bank_settled = s.sol_bank.load().await;
    assert_eq!(sol_bank_settled.pending_unwind_lamports, 0);
    assert_share_value_gain(
        &sol_bank_before_settle,
        &sol_bank_settled,
        vault_gain - expected_debt,
    );
    assert!(test_f.try_load(&record_key).await?.is_none());
    assert!(test_f.try_load(&stake.pubkey()).await?.is_none());
    Ok(())
}

/// A debt below the stake account's rent still settles: the rent refund is the final, full
/// withdraw, so the Stake program never has to leave a reserve behind.
#[tokio::test]
async fn unwind_below_stake_rent_settles() -> anyhow::Result<()> {
    let s = setup(PoolKind::Par, 1, 3_000, true, 0.001).await;
    let test_f = &s.test_f;
    let payer = test_f.payer_keypair();
    let (stake, _, _) = try_unwind(&s, u64::MAX).await?;
    let stake_rent = test_f
        .get_minimum_rent_for_size(StakeStateV2::size_of())
        .await;
    assert!(s.sol_bank.load().await.pending_unwind_lamports < stake_rent);

    let epoch = test_f.get_clock().await.epoch;
    let client = test_f.context.borrow().banks_client.clone();
    let epoch_schedule: EpochSchedule = client.get_sysvar().await?;
    test_f
        .context
        .borrow_mut()
        .warp_to_slot(epoch_schedule.get_last_slot_in_epoch(epoch + 1))?;

    let cranker = Keypair::new();
    let fund = system_instruction::transfer(&payer.pubkey(), &cranker.pubkey(), LAMPORTS_PER_SOL);
    send(test_f, &[fund], &[&payer]).await?;
    let sol_vault = s.sol_bank.get_vault(LIQUIDITY).0;
    let stake_lamports = lamports(test_f, stake.pubkey()).await;
    let record_rent = lamports(test_f, record_pda(stake.pubkey())).await;
    let (vault_before, payer_before) = (
        balance_of(test_f.context.clone(), sol_vault).await,
        lamports(test_f, payer.pubkey()).await,
    );
    let ix = settle_ix(&s, stake.pubkey(), payer.pubkey());
    send(test_f, &[ix], &[&cranker]).await?;
    assert_eq!(s.sol_bank.load().await.pending_unwind_lamports, 0);
    assert_eq!(
        balance_of(test_f.context.clone(), sol_vault).await - vault_before,
        stake_lamports - stake_rent
    );
    assert_eq!(
        lamports(test_f, payer.pubkey()).await - payer_before,
        stake_rent + record_rent
    );
    Ok(())
}

/// The borrow premium repaid by an unwind reaches the vault only at settlement, so it is booked as
/// collected premium only then.
#[tokio::test]
async fn unwind_books_premium_at_settlement() -> anyhow::Result<()> {
    let s = setup(PoolKind::Reserve, LAMPORTS_PER_SOL, 3_000, true, SOL_DEBT).await;
    let test_f = &s.test_f;
    let payer = test_f.payer_keypair();
    let premium = I80F48::from_num(12_345);
    patch_bank(test_f, s.sol_bank.key, |bank| bank.flags |= PREMIUM_ACTIVE).await;
    let mut account = test_f.try_load(&s.user.key).await?.unwrap();
    {
        let user: &mut MarginfiAccount = bytemuck::from_bytes_mut(&mut account.data[8..]);
        let balance = user
            .lending_account
            .balances
            .iter_mut()
            .find(|b| b.is_active() && b.bank_pk == s.sol_bank.key)
            .unwrap();
        // A zero rate snapshot accrues nothing more, so the receivable stays exact.
        balance.premium_outstanding = premium.into();
        balance.premium_rate_snapshot = 0;
    }
    test_f
        .context
        .borrow_mut()
        .set_account(&s.user.key, &account.into());
    let collected_before = I80F48::from(s.sol_bank.load().await.collected_premium_outstanding);

    let (stake, _, _) = try_unwind(&s, u64::MAX).await?;
    assert_eq!(
        I80F48::from(s.sol_bank.load().await.collected_premium_outstanding),
        collected_before
    );
    let record: UnwindRecord = test_f
        .load_and_deserialize(&record_pda(stake.pubkey()))
        .await;
    assert_eq!(I80F48::from(record.premium), premium);

    let ix = settle_ix(&s, stake.pubkey(), payer.pubkey());
    send(test_f, &[ix], &[&payer]).await?;
    assert_eq!(
        I80F48::from(s.sol_bank.load().await.collected_premium_outstanding),
        collected_before + premium
    );
    Ok(())
}

/// A rent recipient that can no longer be credited (here: turned into a program) doesn't block
/// settlement; its rent goes to the vault.
#[tokio::test]
async fn settle_sends_rent_to_vault_when_recipient_is_executable() -> anyhow::Result<()> {
    let s = setup(PoolKind::Reserve, LAMPORTS_PER_SOL, 3_000, true, SOL_DEBT).await;
    let test_f = &s.test_f;
    let payer = test_f.payer_keypair();
    let sol_vault = s.sol_bank.get_vault(LIQUIDITY).0;
    let (stake, _, _) = try_unwind(&s, u64::MAX).await?;
    let record = record_pda(stake.pubkey());
    let principal = s.sol_bank.load().await.pending_unwind_lamports;

    let cranker = Keypair::new();
    let fund = system_instruction::transfer(&payer.pubkey(), &cranker.pubkey(), LAMPORTS_PER_SOL);
    send(test_f, &[fund], &[&payer]).await?;
    let mut recipient = test_f.try_load(&payer.pubkey()).await?.unwrap();
    recipient.executable = true;
    test_f
        .context
        .borrow_mut()
        .set_account(&payer.pubkey(), &recipient.clone().into());

    let stake_lamports = lamports(test_f, stake.pubkey()).await;
    let record_rent = lamports(test_f, record).await;
    let vault_before = lamports(test_f, sol_vault).await;
    let bank_before = s.sol_bank.load().await;

    let ix = settle_ix(&s, stake.pubkey(), payer.pubkey());
    send(test_f, &[ix], &[&cranker]).await?;

    // The stake rent is booked with the rest of the stake; the record's rent is left unsynced.
    assert_eq!(
        lamports(test_f, sol_vault).await - vault_before,
        stake_lamports + record_rent
    );
    assert_eq!(lamports(test_f, payer.pubkey()).await, recipient.lamports);
    let bank = s.sol_bank.load().await;
    assert_eq!(bank.pending_unwind_lamports, 0);
    assert_share_value_gain(&bank_before, &bank, stake_lamports - principal);
    assert!(test_f.try_load(&record).await?.is_none());
    Ok(())
}

#[derive(Debug)]
enum Reject {
    BelowMinimum,
    PendingCap,
    Slippage,
    NoSolDebt,
    NoLstDeposit,
    NotPythLst,
    Frozen,
    PausedBank,
    StalePool,
    WrongAuthority,
}

#[test_case(Reject::BelowMinimum, MarginfiError::UnwindBelowMinimum)]
#[test_case(Reject::PendingCap, MarginfiError::UnwindPendingCapExceeded)]
#[test_case(Reject::Slippage, MarginfiError::SlippageTooHigh)]
#[test_case(Reject::NoSolDebt, MarginfiError::BankAccountNotFound)]
#[test_case(Reject::NoLstDeposit, MarginfiError::BankAccountNotFound)]
#[test_case(Reject::NotPythLst, MarginfiError::StakePoolValidationFailed)]
#[test_case(Reject::Frozen, MarginfiError::AccountFrozen)]
#[test_case(Reject::PausedBank, MarginfiError::BankPaused)]
#[test_case(Reject::StalePool, MarginfiError::StakePoolStale)]
#[test_case(Reject::WrongAuthority, MarginfiError::Unauthorized)]
#[tokio::test]
async fn unwind_lst_rejects(case: Reject, expected: MarginfiError) -> anyhow::Result<()> {
    let s = match case {
        Reject::BelowMinimum => {
            setup(PoolKind::Par, 100 * LAMPORTS_PER_SOL, 3_000, true, SOL_DEBT).await
        }
        Reject::PendingCap => setup(PoolKind::Par, LAMPORTS_PER_SOL, 0, true, SOL_DEBT).await,
        Reject::NoSolDebt => setup(PoolKind::Par, LAMPORTS_PER_SOL, 3_000, true, 0.0).await,
        Reject::NoLstDeposit => {
            setup(PoolKind::Par, LAMPORTS_PER_SOL, 3_000, false, SOL_DEBT).await
        }
        _ => setup(PoolKind::Par, LAMPORTS_PER_SOL, 3_000, true, SOL_DEBT).await,
    };
    let mut max_lst_in = u64::MAX;
    match case {
        // The redemption alone needs at least the 10 SOL debt in LST.
        Reject::Slippage => max_lst_in = 10 * LAMPORTS_PER_SOL - 1,
        Reject::NotPythLst => {
            patch_bank(&s.test_f, s.lst_bank().key, |bank| {
                bank.config.oracle_setup = OracleSetup::PythPushOracle
            })
            .await
        }
        Reject::Frozen => s.user.try_set_freeze(true).await?,
        Reject::PausedBank => {
            let config = BankConfigOpt {
                operational_state: Some(BankOperationalState::Paused),
                ..BankConfigOpt::default()
            };
            s.test_f
                .marginfi_group
                .try_lending_pool_configure_bank(&s.sol_bank, config)
                .await?
        }
        Reject::StalePool => {
            // One epoch behind: still fine for pricing, too old for an exact unwind quote.
            let epoch = s.test_f.get_clock().await.epoch;
            let client = s.test_f.context.borrow().banks_client.clone();
            let schedule: EpochSchedule = client.get_sysvar().await?;
            s.test_f
                .context
                .borrow_mut()
                .warp_to_slot(schedule.get_first_slot_in_epoch(epoch + 1) + 1)?;
            let mut account = s.test_f.try_load(&s.pool.stake_pool).await?.unwrap();
            let mut pool = solana_borsh::v1::try_from_slice_unchecked::<StakePool>(&account.data)?;
            pool.last_update_epoch = epoch;
            pool.serialize(&mut &mut account.data[..])?;
            s.test_f
                .context
                .borrow_mut()
                .set_account(&s.pool.stake_pool, &account.into());
        }
        _ => {}
    }
    let err = match case {
        Reject::WrongAuthority => {
            let payer = s.test_f.payer_keypair();
            let (stake, outsider) = (Keypair::new(), Keypair::new());
            let mut ix = unwind_ix(&s, stake.pubkey(), max_lst_in);
            ix.accounts[2] = AccountMeta::new_readonly(outsider.pubkey(), true);
            let budget = ComputeBudgetInstruction::set_compute_unit_limit(1_400_000);
            send(&s.test_f, &[budget, ix], &[&payer, &stake, &outsider])
                .await
                .expect_err("unwind fails")
        }
        _ => try_unwind(&s, max_lst_in).await.expect_err("unwind fails"),
    };
    assert_custom_error!(err, expected);
    Ok(())
}

/// The unwind must leave the account healthy: here a USDC debt is backed only by the LST that
/// remains, and the same transaction succeeds once that LST counts as collateral again.
#[tokio::test]
async fn unwind_requires_init_health() -> anyhow::Result<()> {
    let s = setup(PoolKind::Par, LAMPORTS_PER_SOL, 3_000, true, SOL_DEBT).await;
    let test_f = &s.test_f;
    let usdc = test_f.get_bank(&BankMint::Usdc);
    let lender = test_f.create_marginfi_account().await;
    let wallet = test_f
        .usdc_mint
        .create_token_account_and_mint_to(1_000)
        .await;
    lender
        .try_bank_deposit(wallet.key, usdc, 1_000, None)
        .await?;
    let destination = test_f.usdc_mint.create_empty_token_account().await;
    s.user.try_bank_borrow(destination.key, usdc, 10).await?;

    let payer = test_f.payer_keypair();
    let try_unwind_with_usdc = || async {
        let stake = Keypair::new();
        let mut ix = unwind_ix(&s, stake.pubkey(), u64::MAX);
        // Post-unwind balances: LST and USDC, replacing the default LST-only accounts.
        ix.accounts.truncate(ix.accounts.len() - 3);
        ix.accounts.extend(
            s.user
                .load_observation_account_metas(vec![], vec![s.sol_bank.key])
                .await,
        );
        let budget = ComputeBudgetInstruction::set_compute_unit_limit(1_400_000);
        send(test_f, &[budget, ix], &[&payer, &stake]).await
    };

    let weight = s.lst_bank().load().await.config.asset_weight_init;
    patch_bank(test_f, s.lst_bank().key, |bank| {
        bank.config.asset_weight_init = I80F48::ZERO.into()
    })
    .await;
    let err = try_unwind_with_usdc().await.unwrap_err();
    assert_custom_error!(err, MarginfiError::RiskEngineInitRejected);

    patch_bank(test_f, s.lst_bank().key, |bank| {
        bank.config.asset_weight_init = weight
    })
    .await;
    try_unwind_with_usdc().await?;
    Ok(())
}

#[tokio::test]
async fn unwind_config_admin_and_bounds() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let sol_bank = add_native_sol_bank(&test_f).await.key;
    let admin = test_f.payer_keypair();
    let outsider = Keypair::new();
    let fund = system_instruction::transfer(&admin.pubkey(), &outsider.pubkey(), LAMPORTS_PER_SOL);
    send(&test_f, &[fund], &[&admin]).await?;

    let ix = config_ix(&test_f, sol_bank, outsider.pubkey(), true, 10_000, 1_000, 1);
    let err = send(&test_f, &[ix], &[&outsider]).await.unwrap_err();
    assert_custom_error!(err, MarginfiError::Unauthorized);

    // Multiplier must be within 1x-3x, the pending cap at most 50%.
    for (fee, cap) in [(9_999, 1_000), (30_001, 1_000), (10_000, 5_001)] {
        let ix = config_ix(&test_f, sol_bank, admin.pubkey(), true, fee, cap, 1);
        let err = send(&test_f, &[ix], &[&admin]).await.unwrap_err();
        assert_custom_error!(err, MarginfiError::InvalidConfig);
    }
    let ix = config_ix(&test_f, sol_bank, admin.pubkey(), true, 30_000, 5_000, 1);
    send(&test_f, &[ix], &[&admin]).await?;

    let ix = config_ix(&test_f, sol_bank, admin.pubkey(), false, 10_000, 5_001, 2);
    let err = send(&test_f, &[ix], &[&admin]).await.unwrap_err();
    assert_custom_error!(err, MarginfiError::InvalidConfig);
    let ix = config_ix(&test_f, sol_bank, outsider.pubkey(), false, 10_000, 0, 2);
    let err = send(&test_f, &[ix], &[&outsider]).await.unwrap_err();
    assert_custom_error!(err, MarginfiError::Unauthorized);

    let ix = config_ix(&test_f, sol_bank, admin.pubkey(), false, 10_000, 0, 2);
    send(&test_f, &[ix], &[&admin]).await?;
    let config: UnwindConfig = test_f.load_and_deserialize(&config_pda(sol_bank)).await;
    assert_eq!(config.fee_multiplier_bps, 10_000);
    assert_eq!(config.max_pending_unwind_bps, 0);
    assert_eq!(config.min_unwind_lamports, 2);
    Ok(())
}
