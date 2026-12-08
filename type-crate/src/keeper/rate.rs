use crate::{constants::SECONDS_PER_YEAR, types::Bank};
use fixed::types::I80F48;

/// A bank's supply index: what one asset share is worth in native tokens, times `multiplier`, a
/// venue bank's exchange rate and one for a native bank. `None` on overflow.
pub fn yield_index(bank: &Bank, multiplier: I80F48) -> Option<I80F48> {
    I80F48::from(bank.asset_share_value).checked_mul(multiplier)
}

/// A bank's debt index: what one liability share is worth in native tokens, times `multiplier`.
/// `None` on overflow.
pub fn debt_index(bank: &Bank, multiplier: I80F48) -> Option<I80F48> {
    I80F48::from(bank.liability_share_value).checked_mul(multiplier)
}

/// The APR an index grew at from `anchor` to `current` over `elapsed` seconds. `None` for a span
/// or an anchor that is not positive, or on overflow.
pub fn realized_apr(anchor: I80F48, current: I80F48, elapsed: i64) -> Option<I80F48> {
    if anchor <= I80F48::ZERO || elapsed <= 0 {
        return None;
    }
    current
        .checked_div(anchor)?
        .checked_sub(I80F48::ONE)?
        .checked_mul(SECONDS_PER_YEAR)?
        .checked_div(I80F48::from_num(elapsed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytemuck::Zeroable;

    #[test]
    fn the_indexes_scale_the_share_values_by_the_venue_multiplier() {
        let mut bank = Bank::zeroed();
        bank.asset_share_value = I80F48::from_num(1.25).into();
        bank.liability_share_value = I80F48::from_num(1.5).into();
        let two = I80F48::from_num(2);
        assert_eq!(
            yield_index(&bank, I80F48::ONE),
            Some(I80F48::from_num(1.25))
        );
        assert_eq!(yield_index(&bank, two), Some(I80F48::from_num(2.5)));
        assert_eq!(debt_index(&bank, two), Some(I80F48::from_num(3)));
        // An index fills the type from half of `I80F48::MAX` at a multiplier of two.
        bank.asset_share_value = (I80F48::MAX / 2 + I80F48::ONE).into();
        bank.liability_share_value = bank.asset_share_value;
        assert_eq!(yield_index(&bank, two), None);
        assert_eq!(debt_index(&bank, two), None);
    }

    #[test]
    fn the_realized_apr_annualizes_the_growth_over_its_span() {
        let year = SECONDS_PER_YEAR.to_num::<i64>();
        let index = |v: f64| I80F48::from_num(v);
        // 6.25% over half a year is 12.5% a year.
        assert_eq!(
            realized_apr(index(1.0), index(1.0625), year / 2),
            Some(index(0.125))
        );
        // The same growth over a full year, and an index that fell 3.125% in one.
        assert_eq!(
            realized_apr(index(1.0), index(1.0625), year),
            Some(index(0.0625))
        );
        assert_eq!(
            realized_apr(index(1.0), index(0.96875), year),
            Some(index(-0.03125))
        );
        // A span or an anchor that is not positive has no rate.
        assert_eq!(realized_apr(index(1.0), index(1.0625), 0), None);
        assert_eq!(realized_apr(index(0.0), index(1.0625), year), None);
        // A growth over `I80F48::MAX / SECONDS_PER_YEAR` does not annualize.
        assert_eq!(realized_apr(index(1.0), I80F48::MAX, 1), None);
    }
}
