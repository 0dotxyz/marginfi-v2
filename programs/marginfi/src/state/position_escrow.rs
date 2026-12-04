use anchor_lang::prelude::*;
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
        bump: u8,
    );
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
        bump: u8,
    ) {
        self.bank = bank;
        self.source_account = source_account;
        self.receiver_account = receiver_account;
        self.receiver_authority = receiver_authority;
        self.memo = memo;
        self.rent_payer = rent_payer;
        self.bump = bump;
    }
}
