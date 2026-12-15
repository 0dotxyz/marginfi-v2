use crate::types::Bank;
use fixed::types::I80F48;

/// Native tokens `bank` holds unlent: its deposits less its borrows. `None` on overflow.
pub fn available_liquidity(bank: &Bank) -> Option<I80F48> {
    let assets = bank.asset_amount(bank.total_asset_shares.into())?;
    let liabilities = bank.liability_amount(bank.total_liability_shares.into())?;
    Some(assets.saturating_sub(liabilities).max(I80F48::ZERO))
}

/// Native tokens that can still be borrowed under `bank`'s borrow limit, one unit short of it.
/// `u64::MAX` when the bank has no limit. `None` on overflow.
pub fn remaining_borrow_capacity(bank: &Bank) -> Option<u64> {
    if bank.config.borrow_limit == u64::MAX {
        return Some(u64::MAX);
    }
    let liabilities = bank.liability_amount(bank.total_liability_shares.into())?;
    I80F48::from_num(bank.config.borrow_limit)
        .saturating_sub(liabilities)
        .saturating_sub(I80F48::ONE)
        .max(I80F48::ZERO)
        .floor()
        .checked_to_num::<u64>()
}

/// The most an open may borrow before a bank stops it: `bank`'s unlent liquidity and borrow limit,
/// and `deposit_room`, what the bank it deposits into can still take. `None` on overflow.
pub fn open_cap(bank: &Bank, deposit_room: Option<u64>) -> Option<u64> {
    let unlent = available_liquidity(bank)?.floor().checked_to_num::<u64>()?;
    let cap = unlent.min(remaining_borrow_capacity(bank)?);
    match deposit_room {
        Some(room) => Some(cap.min(room)),
        None => Some(cap),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytemuck::Zeroable;

    #[test]
    fn an_open_is_capped_by_the_banks_liquidity_and_limits() {
        let mut bank = Bank::zeroed();
        bank.asset_share_value = I80F48::ONE.into();
        bank.liability_share_value = I80F48::ONE.into();
        bank.config.borrow_limit = u64::MAX;
        bank.total_asset_shares = I80F48::from_num(1_000).into();
        bank.total_liability_shares = I80F48::from_num(400).into();
        assert_eq!(available_liquidity(&bank), Some(I80F48::from_num(600)));
        assert_eq!(remaining_borrow_capacity(&bank), Some(u64::MAX));
        assert_eq!(open_cap(&bank, None), Some(600));

        // The borrow limit leaves 100 less the unit held back, and the destination takes 49.
        bank.config.borrow_limit = 500;
        assert_eq!(remaining_borrow_capacity(&bank), Some(99));
        assert_eq!(open_cap(&bank, None), Some(99));
        assert_eq!(open_cap(&bank, Some(49)), Some(49));

        // A bank that owes more than it holds lends nothing.
        bank.total_liability_shares = I80F48::from_num(1_200).into();
        assert_eq!(available_liquidity(&bank), Some(I80F48::ZERO));
        assert_eq!(open_cap(&bank, None), Some(0));
    }
}
