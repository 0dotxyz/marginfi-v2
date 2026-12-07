use crate::{constants::POSITION_ESCROW_EXPIRY_SECONDS, math_error, prelude::MarginfiResult};
use anchor_lang::prelude::*;
use fixed::types::I80F48;
use marginfi_type_crate::types::PositionEscrow;

pub trait PositionEscrowImpl {
    #[allow(clippy::too_many_arguments)]
    fn initialize(
        &mut self,
        bank: Pubkey,
        source_account: Pubkey,
        receiver_account: Pubkey,
        receiver_authority: Pubkey,
        memo: [u8; 16],
        rent_payer: Pubkey,
        asset_shares: I80F48,
        bump: u8,
        current_timestamp: i64,
    ) -> MarginfiResult;
}

impl PositionEscrowImpl for PositionEscrow {
    fn initialize(
        &mut self,
        bank: Pubkey,
        source_account: Pubkey,
        receiver_account: Pubkey,
        receiver_authority: Pubkey,
        memo: [u8; 16],
        rent_payer: Pubkey,
        asset_shares: I80F48,
        bump: u8,
        current_timestamp: i64,
    ) -> MarginfiResult {
        self.bank = bank;
        self.source_account = source_account;
        self.receiver_account = receiver_account;
        self.receiver_authority = receiver_authority;
        self.memo = memo;
        self.rent_payer = rent_payer;
        self.asset_shares = asset_shares.into();
        self.expires_at = current_timestamp
            .checked_add(POSITION_ESCROW_EXPIRY_SECONDS)
            .ok_or_else(math_error!())?;
        self.bump = bump;
        Ok(())
    }
}
