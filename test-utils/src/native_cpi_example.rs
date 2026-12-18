//! Fixtures for `programs/native-cpi-example`, the Anchor-free program that CPIs into marginfi.

use anchor_lang::prelude::*;
use anchor_lang::system_program;
use solana_sdk::instruction::Instruction;
use std::path::PathBuf;

pub const NATIVE_CPI_EXAMPLE_ID: Pubkey = pubkey!("NatCP1EXampLe111111111111111111111111111111");

/// Where `scripts/build-workspace.sh` writes the example's `.so`.
pub fn program_path() -> PathBuf {
    PathBuf::from(std::env::var("SBF_OUT_DIR").unwrap_or_default()).join("native_cpi_example.so")
}

/// `ProgramAccountNotFound` does not name the missing `.so` or the script that builds it.
pub fn require_example_program() {
    let path = program_path();
    assert!(
        path.exists(),
        "{} is missing; run scripts/build-workspace.sh first",
        path.display()
    );
}

pub fn authority_pda() -> Pubkey {
    Pubkey::find_program_address(&[b"authority"], &NATIVE_CPI_EXAMPLE_ID).0
}

/// Accounts mirror the example program's documented order.
pub fn example_ix(group: Pubkey, marginfi_account: Pubkey, fee_payer: Pubkey) -> Instruction {
    Instruction {
        program_id: NATIVE_CPI_EXAMPLE_ID,
        accounts: vec![
            AccountMeta::new_readonly(group, false),
            AccountMeta::new(marginfi_account, true),
            AccountMeta::new_readonly(authority_pda(), false),
            AccountMeta::new(fee_payer, true),
            AccountMeta::new_readonly(system_program::ID, false),
            AccountMeta::new_readonly(marginfi::ID, false),
        ],
        data: vec![],
    }
}
