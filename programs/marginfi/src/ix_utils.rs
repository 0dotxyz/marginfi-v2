use anchor_lang::{
    prelude::*,
    solana_program::instruction::{get_stack_height, Instruction, TRANSACTION_LEVEL_STACK_HEIGHT},
};
use anchor_spl::token_2022::spl_token_2022::instruction::TokenInstruction;
use solana_instructions_sysvar::{load_current_index_checked, load_instruction_at_checked};
use solana_sha256_hasher::{hash, hashv};

use crate::constants::{
    ASSOCIATED_TOKEN_KEY, COMPUTE_PROGRAM_KEY, DFLOW_KEY, JUP_KEY, PDA_FREE_THRESHOLD,
    THIRD_PARTY_CPI_RULES, TITAN_KEY,
};
use crate::{check, check_eq, MarginfiError, MarginfiResult};
use marginfi_type_crate::constants::{
    ix_discriminators as ixd, ASSET_TAG_DEFAULT, ASSET_TAG_DRIFT, ASSET_TAG_JUPLEND,
    ASSET_TAG_KAMINO,
};
use marginfi_type_crate::pdas::{
    DRIFT_PROGRAM_ID, JUPLEND_LENDING_PROGRAM_ID, JUPLEND_LIQUIDITY_PROGRAM_ID, KAMINO_PROGRAM_ID,
};

/// Structs that implement this trait have a `get_hash` tool that returns the function discriminator
pub trait Hashable {
    fn get_hash() -> [u8; 8];
}

/// The function of struct discriminator is constructed from these 8 bytes. Typically, the namespace  
/// is "account" or "state". For instructions it's typically "global".
///
/// e.g. for LiquidateStart:
/// ```
///  let discrim = get_function_hash("global", "liquidate_start")
/// ```
pub fn get_discrim_hash(namespace: &str, name: &str) -> [u8; 8] {
    let preimage = format!("{}:{}", namespace, name);
    let mut sighash = [0u8; 8];
    sighash.copy_from_slice(&hash(preimage.as_bytes()).to_bytes()[..8]);
    sighash
}

/// Validate the given ix hash is the first in the list of ixes, other than compute budget ixes
/// and explicitly allowed ixes (e.g. Kamino refreshes), and appears only once.
///
/// If the ix implements `Hashable`, use `get_hash()` to get the expected hash.
pub fn validate_ix_first(
    ixes: &[Instruction],
    program_id: &Pubkey,
    expected_hash: &[u8],
    allowed_ixs: &[(Pubkey, &[u8])],
) -> MarginfiResult<()> {
    let compute_budget_key = COMPUTE_PROGRAM_KEY;
    let mut expected_ix_encountered = false;

    for instruction in ixes.iter() {
        if instruction.program_id == compute_budget_key {
            continue;
        }

        // Sanity check the instruction is valid
        if instruction.data.len() < 8 {
            // Note: non-anchor programs (e.g. ComputeBudget) can end up in this path.
            return err!(MarginfiError::StartNotFirst);
        }
        let discrim = &instruction.data[0..8];

        // If this is the first non-allowed ix, it is either the start ix, or we fail
        if !expected_ix_encountered {
            if instruction.program_id == *program_id && discrim == expected_hash {
                expected_ix_encountered = true;
            } else if !allowed_ixs.contains(&(instruction.program_id, discrim)) {
                msg!(
                    "Expected ix from program: {:?} w/ hash: {:?}",
                    program_id,
                    expected_hash
                );
                msg!(
                    "Got ix from program: {:?} w/ hash: {:?}",
                    instruction.program_id,
                    instruction.data,
                );
                msg!("Start IX was not the first ix (other than allowed).");
                return err!(MarginfiError::StartNotFirst);
            }
        } else {
            // Already validated the first ix, check that the start ix does not appear again
            if instruction.program_id == *program_id && discrim == expected_hash {
                msg!("Setup IX appears more than once.");
                return err!(MarginfiError::StartRepeats);
            }
        }
    }

    if expected_ix_encountered {
        Ok(())
    } else {
        msg!("Start IX was not found in the TX.");
        err!(MarginfiError::StartNotFirst)
    }
}

/// Validate the given ix hash is the last ix in the list of ixes.
pub fn validate_ix_last(
    ixes: &[Instruction],
    program_id: &Pubkey,
    expected_hash: &[u8],
) -> MarginfiResult<()> {
    let last_ix = ixes.last().unwrap(); // Safe unwrap, ixes.size() >= 1

    // Sanity check the instruction is valid
    if last_ix.data.len() < 8 {
        // Note: non-anchor programs (e.g. ComputeBudget) can end up in this path.
        return err!(MarginfiError::EndNotLast);
    }
    let discrim = &last_ix.data[0..8];

    check!(last_ix.program_id.eq(program_id), MarginfiError::EndNotLast);
    check_eq!(discrim, expected_hash, MarginfiError::EndNotLast);
    Ok(())
}

// We could probably compress this into one chained iter().any(), but it would unreadable
/// Validate that no other ixes from the given program appear, other than those specified in the
/// allowlist of `expected_hashes`
pub fn validate_ixes_exclusive(
    ixes: &[Instruction],
    program_id: &Pubkey,
    expected_hashes: &[&[u8]],
) -> MarginfiResult<()> {
    // Loop over instructions just in the given program
    for ix in ixes.iter().filter(|ix| &ix.program_id == program_id) {
        // Sanity check the instruction is valid
        if ix.data.len() < 8 {
            // We expect only Anchor programs to be inputs here, so this should be impossible.
            panic!("malformed instruction");
        }
        let discrim = &ix.data[0..8];

        // If none of the allowed hashes match, reject
        let is_allowed = expected_hashes.contains(&discrim);
        if !is_allowed {
            msg!("Forbidden ix discrim: {:?}", discrim);
            return err!(MarginfiError::ForbiddenIx);
        }
    }
    Ok(())
}

/*** We might use these later for something like to limit the swap venue to e.g. Jup */

/// Errors if the top-level relative instruction is not the Marginfi program, returns the index of
/// the current ix otherwise
pub fn validate_not_cpi_with_sysvar(sysvar: &AccountInfo) -> MarginfiResult<usize> {
    let mrgn_key = id_crate::ID;
    let current_index: usize = load_current_index_checked(sysvar)?.into();
    let current_ix = load_instruction_at_checked(current_index, sysvar)?;

    if current_ix.program_id != mrgn_key {
        err!(MarginfiError::NotAllowedInCPI)
    } else {
        Ok(current_index)
    }
}

/// Errors if this the instruction calling this is within a CPI as defined by stack height > 1
pub fn validate_not_cpi_by_stack_height() -> MarginfiResult<()> {
    check!(
        get_stack_height() == TRANSACTION_LEVEL_STACK_HEIGHT,
        MarginfiError::NotAllowedInCPI
    );
    Ok(())
}

/// The instruction uses one of the given hard-coded allowed programs.
pub fn validate_program_allowed(
    instruction: &Instruction,
    allowed_keys: &[Pubkey],
) -> MarginfiResult<()> {
    let id = &instruction.program_id;
    if !allowed_keys.iter().any(|key| key.eq(id)) {
        msg!("Forbidden ix program: {:?}", id);
        return err!(MarginfiError::ForbiddenIx);
    }
    Ok(())
}

/// Validate that all instructions in the tx belong to an allowed program key. Returns a Vec of ixes
/// in the same order that they appear in the tx.
///
/// * allowed_keys - Pass None to allow instructions from any program, or pass an array of keys to
///   validate only those programs occur in this tx.
pub fn load_and_validate_instructions(
    sysvar: &AccountInfo,
    allowed_keys: Option<&[Pubkey]>,
) -> Result<Vec<Instruction>> {
    let mut ixes: Vec<Instruction> = Vec::new();
    let mut ix_count = 0;
    loop {
        match load_instruction_at_checked(ix_count, sysvar) {
            Ok(instruction) => {
                if let Some(keys) = allowed_keys {
                    validate_program_allowed(&instruction, keys)?;
                }
                ixes.push(instruction);
                ix_count += 1;
            }
            Err(ProgramError::InvalidArgument) => break, // Passed last ix, stop loop
            Err(e) => {
                msg!("unexpected error {:?}", e);
                panic!("Error reading some ix");
            }
        }
    }
    Ok(ixes)
}

fn validate_rebalance_token_2022_instructions(
    ixes: &[Instruction],
    mint: &Pubkey,
) -> MarginfiResult {
    for ix in ixes
        .iter()
        .filter(|ix| ix.program_id == anchor_spl::token_2022::ID)
    {
        check!(
            matches!(
                TokenInstruction::unpack(&ix.data),
                Ok(TokenInstruction::TransferChecked { .. })
            ),
            MarginfiError::ForbiddenIx
        );
        check!(
            ix.accounts
                .get(1)
                .is_some_and(|account| account.pubkey == *mint),
            MarginfiError::RebalanceMintMismatch
        );
    }
    Ok(())
}

/// Tx-structure sandwich for rebalance: the end instruction must be last, start must be top-level
/// (not CPI), only the marginfi rebalance/withdraw/deposit legs and each venue program's
/// refresh/crank ixs may appear, and every withdraw/deposit leg acts on `marginfi_account` and on
/// one of `banks`. Top-level Token-2022 instructions must be checked transfers of the order's mint.
pub fn validate_rebalance_instructions(
    sysvar: &AccountInfo,
    marginfi_account: &Pubkey,
    banks: &[Pubkey],
    mint: &Pubkey,
) -> MarginfiResult {
    let allowed_programs = [
        id_crate::ID,
        COMPUTE_PROGRAM_KEY,
        KAMINO_PROGRAM_ID,
        DRIFT_PROGRAM_ID,
        JUPLEND_LENDING_PROGRAM_ID,
        JUPLEND_LIQUIDITY_PROGRAM_ID,
        ASSOCIATED_TOKEN_KEY,
        anchor_spl::token::ID,
        anchor_spl::token_2022::ID,
    ];
    let ixes = load_and_validate_instructions(sysvar, Some(&allowed_programs))?;
    validate_ix_last(&ixes, &id_crate::ID, &ixd::END_REBALANCE)?;
    validate_rebalance_token_2022_instructions(&ixes, mint)?;

    // On every native and venue leg, `marginfi_account` is meta index 1 and `bank` is meta index 3.
    const MOVE_LEG_DISCRIMS: [[u8; 8]; 8] = [
        ixd::LENDING_ACCOUNT_WITHDRAW,
        ixd::LENDING_ACCOUNT_DEPOSIT,
        ixd::KAMINO_WITHDRAW,
        ixd::KAMINO_DEPOSIT,
        ixd::DRIFT_WITHDRAW,
        ixd::DRIFT_DEPOSIT,
        ixd::JUPLEND_WITHDRAW,
        ixd::JUPLEND_DEPOSIT,
    ];
    for ix in ixes.iter() {
        if ix.program_id != id_crate::ID || ix.data.len() < 8 {
            continue;
        }
        let discrim = &ix.data[0..8];
        if MOVE_LEG_DISCRIMS.iter().any(|d| &d[..] == discrim) {
            let meta = |i: usize| ix.accounts.get(i).map(|m| m.pubkey);
            check!(
                meta(1) == Some(*marginfi_account),
                MarginfiError::RebalanceForeignAccountLeg
            );
            check!(
                meta(3).is_some_and(|bank| banks.contains(&bank)),
                MarginfiError::RebalanceForeignBankLeg
            );
        }
    }
    // Exactly one start/end pair per sandwich: a start sets ACCOUNT_IN_REBALANCE on its account and
    // only its paired end clears it, so a second start would leave another account's flag set past
    // the tx, where any signer could act on it. `validate_ix_last` pins the final ix to an end but
    // not the counts, so pin them here.
    let count_marginfi_ix = |discrim: &[u8]| {
        ixes.iter()
            .filter(|ix| {
                ix.program_id == id_crate::ID && ix.data.len() >= 8 && &ix.data[0..8] == discrim
            })
            .count()
    };
    check!(
        count_marginfi_ix(&ixd::START_REBALANCE) == 1,
        MarginfiError::RebalanceMalformedSandwich
    );
    check!(
        count_marginfi_ix(&ixd::END_REBALANCE) == 1,
        MarginfiError::RebalanceMalformedSandwich
    );
    validate_ixes_exclusive(
        &ixes,
        &id_crate::ID,
        &[
            &ixd::START_REBALANCE,
            &ixd::END_REBALANCE,
            &ixd::LENDING_ACCOUNT_WITHDRAW,
            &ixd::LENDING_ACCOUNT_DEPOSIT,
            &ixd::KAMINO_WITHDRAW,
            &ixd::KAMINO_DEPOSIT,
            &ixd::DRIFT_WITHDRAW,
            &ixd::DRIFT_DEPOSIT,
            &ixd::JUPLEND_WITHDRAW,
            &ixd::JUPLEND_DEPOSIT,
        ],
    )?;
    validate_venue_cranks_only(&ixes)?;
    validate_not_cpi_by_stack_height()
}

/// Venue programs may appear ONLY as their refresh/crank ixs (which recompute at current
/// utilization without changing it). Any other venue ix (deposit/borrow/withdraw) is rejected,
/// closing the in-sandwich rate-manipulation path.
fn validate_venue_cranks_only(ixes: &[Instruction]) -> MarginfiResult {
    validate_ixes_exclusive(
        ixes,
        &KAMINO_PROGRAM_ID,
        &[
            &ixd::KAMINO_REFRESH_RESERVE,
            &ixd::KAMINO_REFRESH_OBLIGATION,
        ],
    )?;
    validate_ixes_exclusive(
        ixes,
        &DRIFT_PROGRAM_ID,
        &[&ixd::DRIFT_UPDATE_SPOT_MARKET_CUMULATIVE_INTEREST],
    )?;
    // The supply-rate gate reads the JupLend `TokenReserve`, which is refreshed by the LIQUIDITY
    // program's `update_exchange_price`; the LENDING program's `update_rate` refreshes the separate
    // `Lending` account. Allow each crank only on its own program.
    validate_ixes_exclusive(
        ixes,
        &JUPLEND_LIQUIDITY_PROGRAM_ID,
        &[&ixd::JUPLEND_UPDATE_EXCHANGE_PRICE],
    )?;
    validate_ixes_exclusive(
        ixes,
        &JUPLEND_LENDING_PROGRAM_ID,
        &[&ixd::JUPLEND_UPDATE_RATE],
    )
}

/// Which side a sandwich serves: an open runs borrow and deposit legs, a close withdraw and repay
/// legs, all laid out as `(group, marginfi_account, authority, bank, token_account, ...)`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BorrowOrderSide {
    Open,
    Close,
}

/// What a borrow-order sandwich's legs are bound to.
pub struct BorrowOrderLegBinding {
    pub side: BorrowOrderSide,
    pub marginfi_account: Pubkey,
    /// The order's borrow bank: what borrow legs borrow from and repay legs repay to.
    pub bank: Pubkey,
    /// The bank a deposit or withdraw leg acts on and its asset tag, which names the venue the leg
    /// runs on; `None` for a wallet order's open, which admits no deposit legs.
    pub asset_bank: Option<(Pubkey, u8)>,
    /// The authority's token account a wallet order's borrow must deliver to.
    pub wallet_destination: Option<Pubkey>,
    /// Whether the close sells collateral, which admits the swap programs.
    pub sells_collateral: bool,
}

/// The instruction that deposits into (an open) or withdraws from (a close) an asset bank of
/// `asset_tag`: its venue's leg, or the native one.
fn asset_leg(side: BorrowOrderSide, asset_tag: u8) -> [u8; 8] {
    match (side, asset_tag) {
        (BorrowOrderSide::Open, ASSET_TAG_KAMINO) => ixd::KAMINO_DEPOSIT,
        (BorrowOrderSide::Open, ASSET_TAG_DRIFT) => ixd::DRIFT_DEPOSIT,
        (BorrowOrderSide::Open, ASSET_TAG_JUPLEND) => ixd::JUPLEND_DEPOSIT,
        (BorrowOrderSide::Open, _) => ixd::LENDING_ACCOUNT_DEPOSIT,
        (BorrowOrderSide::Close, ASSET_TAG_KAMINO) => ixd::KAMINO_WITHDRAW,
        (BorrowOrderSide::Close, ASSET_TAG_DRIFT) => ixd::DRIFT_WITHDRAW,
        (BorrowOrderSide::Close, ASSET_TAG_JUPLEND) => ixd::JUPLEND_WITHDRAW,
        (BorrowOrderSide::Close, _) => ixd::LENDING_ACCOUNT_WITHDRAW,
    }
}

/// The programs a borrow-order sandwich may call. A close that sells collateral adds the swaps.
fn borrow_order_programs(sells_collateral: bool) -> &'static [Pubkey] {
    const SWAPS: usize = 3;
    const PROGRAMS: [Pubkey; 10] = [
        id_crate::ID,
        COMPUTE_PROGRAM_KEY,
        ASSOCIATED_TOKEN_KEY,
        KAMINO_PROGRAM_ID,
        DRIFT_PROGRAM_ID,
        JUPLEND_LENDING_PROGRAM_ID,
        JUPLEND_LIQUIDITY_PROGRAM_ID,
        JUP_KEY,
        TITAN_KEY,
        DFLOW_KEY,
    ];
    if sells_collateral {
        &PROGRAMS
    } else {
        &PROGRAMS[..PROGRAMS.len() - SWAPS]
    }
}

/// Tx-structure sandwich for a borrow-order fill: end last, start top-level, only the side's
/// start/end pair, its two legs bound per [`BorrowOrderLegBinding`], venue cranks, and swaps.
pub fn validate_borrow_order_instructions(
    sysvar: &AccountInfo,
    binding: &BorrowOrderLegBinding,
) -> MarginfiResult {
    let allowed_programs = borrow_order_programs(binding.sells_collateral);
    let ixes = load_and_validate_instructions(sysvar, Some(allowed_programs))?;

    // (start, end, leg on the borrow bank)
    let (start, end, bank_leg): ([u8; 8], [u8; 8], [u8; 8]) = match binding.side {
        BorrowOrderSide::Open => (
            ixd::START_BORROW_ORDER_OPEN,
            ixd::END_BORROW_ORDER_OPEN,
            ixd::LENDING_ACCOUNT_BORROW,
        ),
        BorrowOrderSide::Close => (
            ixd::START_BORROW_ORDER_CLOSE,
            ixd::END_BORROW_ORDER_CLOSE,
            ixd::LENDING_ACCOUNT_REPAY,
        ),
    };
    let asset_tag = binding.asset_bank.map_or(ASSET_TAG_DEFAULT, |bank| bank.1);
    let asset_leg = asset_leg(binding.side, asset_tag);
    validate_ix_last(&ixes, &id_crate::ID, &end)?;

    const ACCOUNT_META: usize = 1;
    const BANK_META: usize = 3;
    const TOKEN_ACCOUNT_META: usize = 4;
    let meta = |ix: &Instruction, i: usize| -> MarginfiResult<Pubkey> {
        ix.accounts
            .get(i)
            .map(|m| m.pubkey)
            .ok_or_else(|| error!(MarginfiError::BorrowOrderForeignAccountLeg))
    };
    for ix in ixes.iter() {
        if ix.program_id != id_crate::ID || ix.data.len() < 8 {
            continue;
        }
        let discrim = &ix.data[0..8];
        let on_bank = discrim == bank_leg;
        let on_asset_bank = discrim == asset_leg;
        if !(on_bank || on_asset_bank) {
            continue;
        }
        check!(
            meta(ix, ACCOUNT_META)? == binding.marginfi_account,
            MarginfiError::BorrowOrderForeignAccountLeg
        );
        if on_bank {
            check!(
                meta(ix, BANK_META)? == binding.bank,
                MarginfiError::BorrowOrderLegBankMismatch
            );
            if let Some(wallet) = binding.wallet_destination {
                check!(
                    meta(ix, TOKEN_ACCOUNT_META)? == wallet,
                    MarginfiError::BorrowOrderWrongDestination
                );
            }
        } else {
            let (asset_bank, _) = binding
                .asset_bank
                .ok_or_else(|| error!(MarginfiError::BorrowOrderLegBankMismatch))?;
            check!(
                meta(ix, BANK_META)? == asset_bank,
                MarginfiError::BorrowOrderLegBankMismatch
            );
        }
    }

    // A second start would leave another account's flag set past the transaction.
    let count = |discrim: &[u8]| {
        ixes.iter()
            .filter(|ix| {
                ix.program_id == id_crate::ID && ix.data.len() >= 8 && &ix.data[0..8] == discrim
            })
            .count()
    };
    check!(
        count(&start) == 1 && count(&end) == 1,
        MarginfiError::BorrowOrderMalformedSandwich
    );
    validate_ixes_exclusive(&ixes, &id_crate::ID, &[&start, &end, &bank_leg, &asset_leg])?;
    validate_venue_cranks_only(&ixes)?;
    validate_not_cpi_by_stack_height()
}

/// Finds the hash of a slice of keys, sorting them before hashing
pub fn keys_sha256_hash(keys: &[Pubkey]) -> [u8; 32] {
    let mut slices: Vec<&[u8]> = keys.iter().map(|pk| pk.as_ref()).collect();
    slices.sort_unstable();
    hashv(&slices).to_bytes()
}

/// third_party_id > PDA_FREE_THRESHOLD are restricted, contact us to secure one.
///
///
/// Returns:
/// - Ok(true)  => it *is* a CPI from the allowed program for `third_party_id`, or uses an
///   unrestricted seed that isn't subject to any limits.
/// - Ok(false) => not a CPI (direct call) OR CPI from a different program that has not registered
///   that seed.
pub fn is_allowed_cpi_for_third_party_id(
    sysvar_info: &AccountInfo,
    third_party_id: u16,
) -> MarginfiResult<bool> {
    // Free tier: no gating at all.
    if third_party_id < PDA_FREE_THRESHOLD {
        return Ok(true);
    }

    // Restricted tier: must have a rule.
    let allowed_program = match THIRD_PARTY_CPI_RULES
        .iter()
        .find(|(id, _)| *id == third_party_id)
        .map(|(_, program_id)| *program_id)
    {
        Some(p) => p,
        None => {
            return Ok(false);
        }
    };

    let current_ix_index = load_current_index_checked(sysvar_info)?;
    let current_ixn = load_instruction_at_checked(current_ix_index as usize, sysvar_info)?;

    // If the current (top-level) instruction is *this* program, it's a direct call (not CPI) -> no
    // "third party" id allowed in the restricted zone.
    if current_ixn.program_id == crate::ID {
        return Ok(false);
    }

    Ok(current_ixn.program_id == allowed_program)
}

/// Rejects the transaction if any of its instructions is the system program's
/// `AdvanceNonceAccount`.
///
/// A durable-nonce transaction is signed once and can be held for an unbounded time before it is
/// submitted, so an admin signature would no longer reflect the admin's intent at signing time.
/// The runtime only treats a transaction as nonced when `AdvanceNonceAccount` is instruction 0
/// (`SanitizedMessage::get_durable_nonce`, matching on the data prefix `[4, 0, 0, 0]`), but admin
/// operations have no reason to advance a nonce at any position, so the whole transaction is
/// scanned rather than relying on that detail.
pub fn check_no_durable_nonce(sysvar: &AccountInfo) -> MarginfiResult {
    const ADVANCE_NONCE_ACCOUNT_DATA: [u8; 4] = 4u32.to_le_bytes();

    let advances_nonce = load_and_validate_instructions(sysvar, None)?
        .iter()
        .any(|ix| {
            ix.program_id == anchor_lang::solana_program::system_program::ID
                && ix.data.get(..4) == Some(&ADVANCE_NONCE_ACCOUNT_DATA)
        });
    check!(!advances_nonce, MarginfiError::DurableNonceNotAllowed);

    Ok(())
}

#[cfg(test)]
mod tests {
    use marginfi_type_crate::constants::{discriminators, ix_discriminators};
    use pretty_assertions::assert_eq;

    use crate::{
        DriftWithdraw, EndDeleverage, EndExecuteOrder, EndLiquidation, InitLiquidationRecord,
        KaminoWithdraw, LendingAccountEndFlashloan, LendingAccountRepay,
        LendingAccountStartFlashloan, LendingAccountWithdraw, StartDeleverage, StartExecuteOrder,
        StartLiquidation,
    };

    use super::*;

    #[test]
    fn a_borrow_order_sandwich_admits_swaps_only_for_a_sale_of_collateral() {
        let swaps = [JUP_KEY, TITAN_KEY, DFLOW_KEY];
        let (plain, selling) = (borrow_order_programs(false), borrow_order_programs(true));
        assert!(swaps.iter().all(|swap| selling.contains(swap)));
        assert!(swaps.iter().all(|swap| !plain.contains(swap)));
        // The swaps are all a sale adds.
        assert_eq!(selling.len(), plain.len() + swaps.len());
        assert_eq!(selling[..plain.len()], *plain);
        assert!(plain.contains(&id_crate::ID) && plain.contains(&KAMINO_PROGRAM_ID));
    }

    #[test]
    fn check_struct_discrims_generated() {
        let got_bank = get_discrim_hash("account", "Bank");
        let want_bank = discriminators::BANK;
        assert_eq!(got_bank, want_bank);

        let got_group = get_discrim_hash("account", "MarginfiGroup");
        let want_group = discriminators::GROUP;
        assert_eq!(got_group, want_group);

        let got_account = get_discrim_hash("account", "MarginfiAccount");
        let want_account = discriminators::ACCOUNT;
        assert_eq!(got_account, want_account);

        let got_fee_state = get_discrim_hash("account", "FeeState");
        let want_fee_state = discriminators::FEE_STATE;
        assert_eq!(got_fee_state, want_fee_state);

        let got_staked = get_discrim_hash("account", "StakedSettings");
        let want_staked = discriminators::STAKED_SETTINGS;
        assert_eq!(got_staked, want_staked);

        let got_liquidation = get_discrim_hash("account", "LiquidationRecord");
        let want_liquidation = discriminators::LIQUIDATION_RECORD;
        assert_eq!(got_liquidation, want_liquidation);

        let got_order = get_discrim_hash("account", "Order");
        let want_order = discriminators::ORDER;
        assert_eq!(got_order, want_order);

        let got_exec_record = get_discrim_hash("account", "ExecuteOrderRecord");
        let want_exec_record = discriminators::EXECUTE_ORDER_RECORD;
        assert_eq!(got_exec_record, want_exec_record);
    }

    #[test]
    fn check_instruction_hash_generated() {
        let got_init = InitLiquidationRecord::get_hash();
        let want_init = ix_discriminators::INIT_LIQUIDATION_RECORD;
        assert_eq!(got_init, want_init);

        let got_start = StartLiquidation::get_hash();
        let want_start = ix_discriminators::START_LIQUIDATION;
        assert_eq!(got_start, want_start);

        let got_end = EndLiquidation::get_hash();
        let want_end = ix_discriminators::END_LIQUIDATION;
        assert_eq!(got_end, want_end);

        let got_withdraw = LendingAccountWithdraw::get_hash();
        let want_withdraw = ix_discriminators::LENDING_ACCOUNT_WITHDRAW;
        assert_eq!(got_withdraw, want_withdraw);

        let got_repay = LendingAccountRepay::get_hash();
        let want_repay = ix_discriminators::LENDING_ACCOUNT_REPAY;
        assert_eq!(got_repay, want_repay);

        let got_flash = LendingAccountStartFlashloan::get_hash();
        let want_flash = ix_discriminators::START_FLASHLOAN;
        assert_eq!(got_flash, want_flash);

        let got_flash = LendingAccountEndFlashloan::get_hash();
        let want_flash = ix_discriminators::END_FLASHLOAN;
        assert_eq!(got_flash, want_flash);

        let got_start = StartDeleverage::get_hash();
        let want_start = ix_discriminators::START_DELEVERAGE;
        assert_eq!(got_start, want_start);

        let got_end = EndDeleverage::get_hash();
        let want_end = ix_discriminators::END_DELEVERAGE;
        assert_eq!(got_end, want_end);

        let got_drift = DriftWithdraw::get_hash();
        let want_drift = ix_discriminators::DRIFT_WITHDRAW;
        assert_eq!(got_drift, want_drift);

        let got_kamino = KaminoWithdraw::get_hash();
        let want_kamino = ix_discriminators::KAMINO_WITHDRAW;
        assert_eq!(got_kamino, want_kamino);

        let got_start_exec = StartExecuteOrder::get_hash();
        let want_start_exec = ix_discriminators::START_EXECUTE_ORDER;
        assert_eq!(got_start_exec, want_start_exec);

        let got_end_exec = EndExecuteOrder::get_hash();
        let want_end_exec = ix_discriminators::END_EXECUTE_ORDER;
        assert_eq!(got_end_exec, want_end_exec);
    }

    #[test]
    fn venue_crank_discrims_match_anchor() {
        // The foreign venue crank discriminators must equal the standard anchor derivation.
        assert_eq!(
            get_discrim_hash("global", "refresh_reserve"),
            ix_discriminators::KAMINO_REFRESH_RESERVE
        );
        assert_eq!(
            get_discrim_hash("global", "refresh_obligation"),
            ix_discriminators::KAMINO_REFRESH_OBLIGATION
        );
        assert_eq!(
            get_discrim_hash("global", "update_spot_market_cumulative_interest"),
            ix_discriminators::DRIFT_UPDATE_SPOT_MARKET_CUMULATIVE_INTEREST
        );
        assert_eq!(
            get_discrim_hash("global", "update_rate"),
            ix_discriminators::JUPLEND_UPDATE_RATE
        );
        assert_eq!(
            get_discrim_hash("global", "update_exchange_price"),
            ix_discriminators::JUPLEND_UPDATE_EXCHANGE_PRICE
        );
    }

    #[test]
    fn rebalance_allowlist_rejects_venue_mutations() {
        let kamino_ix = |discrim: [u8; 8]| Instruction {
            program_id: KAMINO_PROGRAM_ID,
            accounts: vec![],
            data: discrim.to_vec(),
        };
        let cranks: &[&[u8]] = &[
            &ix_discriminators::KAMINO_REFRESH_RESERVE,
            &ix_discriminators::KAMINO_REFRESH_OBLIGATION,
        ];
        // A refresh crank is permitted...
        assert!(validate_ixes_exclusive(
            &[kamino_ix(ix_discriminators::KAMINO_REFRESH_RESERVE)],
            &KAMINO_PROGRAM_ID,
            cranks,
        )
        .is_ok());
        // ...but a rate-manipulating Kamino deposit is rejected.
        assert!(validate_ixes_exclusive(
            &[
                kamino_ix(ix_discriminators::KAMINO_REFRESH_RESERVE),
                kamino_ix(ix_discriminators::KAMINO_DEPOSIT),
            ],
            &KAMINO_PROGRAM_ID,
            cranks,
        )
        .is_err());
    }

    #[test]
    fn rebalance_token_2022_only_allows_checked_transfers_of_order_mint() {
        use anchor_lang::solana_program::instruction::AccountMeta;

        let mint = Pubkey::new_unique();
        let other_mint = Pubkey::new_unique();
        let checked_transfer = Instruction {
            program_id: anchor_spl::token_2022::ID,
            accounts: vec![
                AccountMeta::new(Pubkey::new_unique(), false),
                AccountMeta::new_readonly(mint, false),
                AccountMeta::new(Pubkey::new_unique(), false),
                AccountMeta::new_readonly(Pubkey::new_unique(), true),
            ],
            data: TokenInstruction::TransferChecked {
                amount: 1,
                decimals: 6,
            }
            .pack(),
        };

        assert!(
            validate_rebalance_token_2022_instructions(&[checked_transfer.clone()], &mint).is_ok()
        );

        let mut foreign_mint = checked_transfer.clone();
        foreign_mint.accounts[1].pubkey = other_mint;
        assert!(validate_rebalance_token_2022_instructions(&[foreign_mint], &mint).is_err());

        let mut unchecked_transfer = checked_transfer.clone();
        unchecked_transfer.data = vec![3, 1, 0, 0, 0, 0, 0, 0, 0];
        assert!(validate_rebalance_token_2022_instructions(&[unchecked_transfer], &mint).is_err());

        let mut mint_to = checked_transfer.clone();
        mint_to.data = TokenInstruction::MintToChecked {
            amount: 1,
            decimals: 6,
        }
        .pack();
        assert!(validate_rebalance_token_2022_instructions(&[mint_to], &mint).is_err());

        let mut malformed = checked_transfer.clone();
        malformed.data = vec![12];
        assert!(validate_rebalance_token_2022_instructions(&[malformed], &mint).is_err());

        let mut missing_mint = checked_transfer;
        missing_mint.accounts.truncate(1);
        assert!(validate_rebalance_token_2022_instructions(&[missing_mint], &mint).is_err());
    }

    /// The golden discriminator constants must match the generated IDL
    /// (`target/idl/marginfi.json`). The tests above pin them against the in-code hash; this pins
    /// them against the client-facing IDL too, so renaming an account/instruction in the program
    /// (which changes its IDL name + discriminator) trips this instead of silently shipping a
    /// breaking change. Requires a fresh IDL: run `anchor build -p marginfi` first.
    #[test]
    fn check_discrims_match_idl() {
        let idl_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../target/idl/marginfi.json"
        );
        // The IDL is a build artifact (`anchor build -p marginfi`). When it's absent (e.g. the
        // plain `cargo test --lib` job that never runs anchor build) skip rather than fail; the
        // check still runs locally and in any job that builds the IDL first.
        let idl_str = match std::fs::read_to_string(idl_path) {
            Ok(s) => s,
            Err(_) => {
                eprintln!("skipping check_discrims_match_idl: {idl_path} not found (run `anchor build -p marginfi` to enable)");
                return;
            }
        };
        let idl: serde_json::Value =
            serde_json::from_str(&idl_str).expect("marginfi.json is not valid JSON");

        // name -> 8-byte discriminator, for the IDL's `accounts` or `instructions` section
        let discrim_map = |section: &str| -> std::collections::HashMap<String, [u8; 8]> {
            idl[section]
                .as_array()
                .unwrap_or_else(|| panic!("IDL has no `{section}` array"))
                .iter()
                .map(|entry| {
                    let name = entry["name"].as_str().unwrap().to_string();
                    let bytes: Vec<u8> = entry["discriminator"]
                        .as_array()
                        .unwrap_or_else(|| panic!("`{name}` has no discriminator in the IDL"))
                        .iter()
                        .map(|b| b.as_u64().unwrap() as u8)
                        .collect();
                    let arr: [u8; 8] = bytes.try_into().expect("discriminator must be 8 bytes");
                    (name, arr)
                })
                .collect()
        };
        let idl_accounts = discrim_map("accounts");
        let idl_ixs = discrim_map("instructions");

        let check =
            |map: &std::collections::HashMap<String, [u8; 8]>, idl_name: &str, want: [u8; 8]| {
                let got = map.get(idl_name).unwrap_or_else(|| {
                    panic!("IDL is missing `{idl_name}` (renamed in the program?)")
                });
                assert_eq!(*got, want, "discriminator drift for `{idl_name}`");
            };

        // Accounts (constant -> IDL account name)
        check(&idl_accounts, "MarginfiGroup", discriminators::GROUP);
        check(&idl_accounts, "Bank", discriminators::BANK);
        check(&idl_accounts, "MarginfiAccount", discriminators::ACCOUNT);
        check(&idl_accounts, "FeeState", discriminators::FEE_STATE);
        check(
            &idl_accounts,
            "StakedSettings",
            discriminators::STAKED_SETTINGS,
        );
        check(
            &idl_accounts,
            "LiquidationRecord",
            discriminators::LIQUIDATION_RECORD,
        );
        check(&idl_accounts, "Order", discriminators::ORDER);
        check(
            &idl_accounts,
            "ExecuteOrderRecord",
            discriminators::EXECUTE_ORDER_RECORD,
        );
        check(&idl_accounts, "BankMetadata", discriminators::BANK_METADATA);

        // Instructions (constant -> IDL instruction name)
        check(
            &idl_ixs,
            "marginfi_account_init_liq_record",
            ix_discriminators::INIT_LIQUIDATION_RECORD,
        );
        check(
            &idl_ixs,
            "start_liquidation",
            ix_discriminators::START_LIQUIDATION,
        );
        check(
            &idl_ixs,
            "end_liquidation",
            ix_discriminators::END_LIQUIDATION,
        );
        check(
            &idl_ixs,
            "marginfi_account_start_execute_order",
            ix_discriminators::START_EXECUTE_ORDER,
        );
        check(
            &idl_ixs,
            "marginfi_account_end_execute_order",
            ix_discriminators::END_EXECUTE_ORDER,
        );
        check(
            &idl_ixs,
            "lending_account_withdraw",
            ix_discriminators::LENDING_ACCOUNT_WITHDRAW,
        );
        check(
            &idl_ixs,
            "lending_account_repay",
            ix_discriminators::LENDING_ACCOUNT_REPAY,
        );
        check(
            &idl_ixs,
            "kamino_withdraw",
            ix_discriminators::KAMINO_WITHDRAW,
        );
        check(
            &idl_ixs,
            "drift_withdraw",
            ix_discriminators::DRIFT_WITHDRAW,
        );
        check(
            &idl_ixs,
            "juplend_withdraw",
            ix_discriminators::JUPLEND_WITHDRAW,
        );
        check(
            &idl_ixs,
            "lending_account_start_flashloan",
            ix_discriminators::START_FLASHLOAN,
        );
        check(
            &idl_ixs,
            "lending_account_end_flashloan",
            ix_discriminators::END_FLASHLOAN,
        );
        check(
            &idl_ixs,
            "start_deleverage",
            ix_discriminators::START_DELEVERAGE,
        );
        check(
            &idl_ixs,
            "end_deleverage",
            ix_discriminators::END_DELEVERAGE,
        );
        check(
            &idl_ixs,
            "marginfi_account_start_rebalance",
            ix_discriminators::START_REBALANCE,
        );
        check(
            &idl_ixs,
            "marginfi_account_end_rebalance",
            ix_discriminators::END_REBALANCE,
        );
        check(
            &idl_ixs,
            "lending_account_deposit",
            ix_discriminators::LENDING_ACCOUNT_DEPOSIT,
        );
        check(
            &idl_ixs,
            "kamino_deposit",
            ix_discriminators::KAMINO_DEPOSIT,
        );
        check(&idl_ixs, "drift_deposit", ix_discriminators::DRIFT_DEPOSIT);
        check(
            &idl_ixs,
            "juplend_deposit",
            ix_discriminators::JUPLEND_DEPOSIT,
        );
        check(
            &idl_ixs,
            "lending_account_borrow",
            ix_discriminators::LENDING_ACCOUNT_BORROW,
        );
        check(
            &idl_ixs,
            "marginfi_account_start_borrow_order_open",
            ix_discriminators::START_BORROW_ORDER_OPEN,
        );
        check(
            &idl_ixs,
            "marginfi_account_end_borrow_order_open",
            ix_discriminators::END_BORROW_ORDER_OPEN,
        );
        check(
            &idl_ixs,
            "marginfi_account_start_borrow_order_close",
            ix_discriminators::START_BORROW_ORDER_CLOSE,
        );
        check(
            &idl_ixs,
            "marginfi_account_end_borrow_order_close",
            ix_discriminators::END_BORROW_ORDER_CLOSE,
        );
    }
}
