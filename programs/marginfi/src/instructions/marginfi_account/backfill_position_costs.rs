use anchor_lang::prelude::*;
use marginfi_type_crate::types::{Bank, MarginfiAccount};

use crate::{
    check, check_eq, state::marginfi_account::refresh_balance_cost_flags, MarginfiError,
    MarginfiResult,
};

/// Refresh every active balance from its bank. Supply exactly one bank per active balance,
/// in balance order; oracle accounts are not needed. Existing over-budget accounts are allowed.
/// Call again after a bank's circuit breaker setting changes; initialized flags do not indicate
/// whether the snapshot is current.
pub fn backfill_position_costs<'info>(
    ctx: Context<'info, BackfillPositionCosts<'info>>,
) -> MarginfiResult {
    let mut account = ctx.accounts.marginfi_account.load_mut()?;
    refresh_position_costs(&mut account, ctx.remaining_accounts)
}

fn refresh_position_costs<'info>(
    account: &mut MarginfiAccount,
    bank_accounts: &'info [AccountInfo<'info>],
) -> MarginfiResult {
    let group = account.group;
    check_eq!(
        account
            .lending_account
            .balances
            .iter()
            .filter(|b| b.is_active())
            .count(),
        bank_accounts.len(),
        MarginfiError::InvalidBankAccount
    );

    for (balance, bank_info) in account
        .lending_account
        .balances
        .iter_mut()
        .filter(|b| b.is_active())
        .zip(bank_accounts.iter())
    {
        check_eq!(
            balance.bank_pk,
            *bank_info.key,
            MarginfiError::InvalidBankAccount
        );
        let bank_loader = AccountLoader::<Bank>::try_from(bank_info)?;
        let bank = bank_loader.load()?;
        check!(bank.group == group, MarginfiError::InvalidGroup);
        refresh_balance_cost_flags(balance, &bank);
    }
    Ok(())
}

#[derive(Accounts)]
pub struct BackfillPositionCosts<'info> {
    #[account(mut)]
    pub marginfi_account: AccountLoader<'info, MarginfiAccount>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytemuck::Zeroable;
    use marginfi_type_crate::{
        constants::CIRCUIT_BREAKER_ENABLED,
        types::{OracleSetup, BALANCE_CIRCUIT_BREAKER, BALANCE_COST_INITIALIZED},
    };

    #[test]
    fn refresh_validates_bank_and_updates_existing_balances() {
        let group = Pubkey::new_unique();
        let bank_key = Pubkey::new_unique();
        let other_key = Pubkey::new_unique();
        let mut account = MarginfiAccount::zeroed();
        account.group = group;
        account.lending_account.balances[0].active = 1;
        account.lending_account.balances[0].bank_pk = bank_key;
        account.lending_account.balances[0].set_receivership_collateral(true);
        let mut bank = Bank::zeroed();
        bank.group = group;
        bank.config.oracle_setup = OracleSetup::PythLST;
        bank.flags |= CIRCUIT_BREAKER_ENABLED;
        let mut data = vec![0u64; 1 + std::mem::size_of::<Bank>() / 8];
        let bytes: &mut [u8] = bytemuck::cast_slice_mut(&mut data);
        bytes[..8].copy_from_slice(<Bank as Discriminator>::DISCRIMINATOR);
        bytes[8..].copy_from_slice(bytemuck::bytes_of(&bank));
        let mut lamports = 1;
        let info = AccountInfo::new(
            &bank_key,
            false,
            false,
            &mut lamports,
            bytes,
            &crate::ID,
            false,
        );

        assert!(refresh_position_costs(&mut account, &[]).is_err());
        account.lending_account.balances[0].bank_pk = other_key;
        assert!(refresh_position_costs(&mut account, std::slice::from_ref(&info)).is_err());
        account.lending_account.balances[0].bank_pk = bank_key;
        account.group = other_key;
        assert!(refresh_position_costs(&mut account, std::slice::from_ref(&info)).is_err());
        account.group = group;

        refresh_position_costs(&mut account, std::slice::from_ref(&info)).unwrap();
        let balance = &account.lending_account.balances[0];
        assert_eq!(
            crate::state::marginfi_account::position_cost(balance.flags),
            220_000
        );
        assert_ne!(balance.flags & BALANCE_COST_INITIALIZED, 0);
        assert_ne!(balance.flags & BALANCE_CIRCUIT_BREAKER, 0);
        assert!(balance.is_receivership_collateral());
        let flags = balance.flags;
        refresh_position_costs(&mut account, std::slice::from_ref(&info)).unwrap();
        assert_eq!(account.lending_account.balances[0].flags, flags);

        bank.flags &= !CIRCUIT_BREAKER_ENABLED;
        info.try_borrow_mut_data().unwrap()[8..].copy_from_slice(bytemuck::bytes_of(&bank));
        refresh_position_costs(&mut account, std::slice::from_ref(&info)).unwrap();
        assert_eq!(
            crate::state::marginfi_account::position_cost(
                account.lending_account.balances[0].flags
            ),
            200_000
        );
    }
}
