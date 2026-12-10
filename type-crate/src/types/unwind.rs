#[cfg(not(feature = "anchor"))]
use {
    super::Pubkey,
    bytemuck::{Pod, Zeroable},
};

use super::WrappedI80F48;
use crate::{assert_struct_align, assert_struct_size, constants::discriminators};

#[cfg(feature = "anchor")]
use anchor_lang::prelude::*;

assert_struct_size!(UnwindConfig, 88);
assert_struct_align!(UnwindConfig, 8);
/// Per-SOL-bank unwind settings. PDA: `[UNWIND_CONFIG_SEED, sol_bank]`.
#[repr(C)]
#[cfg_attr(feature = "anchor", account(zero_copy))]
#[cfg_attr(
    not(feature = "anchor"),
    derive(Debug, PartialEq, Pod, Zeroable, Copy, Clone)
)]
pub struct UnwindConfig {
    /// Fee = projected SOL borrow interest until epoch end × this multiplier, in bps. The interest
    /// is priced at no less than the curve's lowest-kink utilization. Paid to the protocol.
    pub fee_multiplier_bps: u32,
    /// Cap on the SOL bank's `pending_unwind_lamports`, in bps of its total assets. Checked only
    /// when an unwind opens; later withdrawals can push the ratio above it.
    pub max_pending_unwind_bps: u32,
    /// Smallest SOL debt that may be unwound, in lamports.
    pub min_unwind_lamports: u64,
    pub bump: u8,
    pub _pad0: [u8; 7],
    pub _reserved0: [u64; 8],
}

impl UnwindConfig {
    pub const LEN: usize = std::mem::size_of::<UnwindConfig>();
    pub const DISCRIMINATOR: [u8; 8] = discriminators::UNWIND_CONFIG;
}

assert_struct_size!(UnwindRecord, 120);
assert_struct_align!(UnwindRecord, 8);
/// An unwind's SOL still deactivating in `stake_account`. PDA: `[UNWIND_RECORD_SEED, stake_account]`.
#[repr(C)]
#[cfg_attr(feature = "anchor", account(zero_copy))]
#[cfg_attr(
    not(feature = "anchor"),
    derive(Debug, PartialEq, Pod, Zeroable, Copy, Clone)
)]
pub struct UnwindRecord {
    pub sol_bank: Pubkey,
    /// Paid the record and stake account rent; refunded on settle.
    pub rent_recipient: Pubkey,
    /// SOL debt repaid by the unwind, owed to the SOL bank's liquidity vault.
    pub principal_lamports: u64,
    /// The stake account's rent, paid by `rent_recipient`.
    pub stake_rent_prefund_lamports: u64,
    pub bump: u8,
    pub _pad0: [u8; 7],
    /// The borrow premium included in `principal_lamports`, booked as collected premium on the SOL
    /// bank only at settlement, when its lamports reach the vault.
    pub premium: WrappedI80F48,
    pub _reserved0: [u64; 2],
}

impl UnwindRecord {
    pub const LEN: usize = std::mem::size_of::<UnwindRecord>();
    pub const DISCRIMINATOR: [u8; 8] = discriminators::UNWIND_RECORD;
}
