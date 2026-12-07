use fixed::types::I80F48;

/// Whether a rebalance move earned more where it went: the destination's supply index outgrew
/// the source's between the move and a later reading. `None` on overflow.
pub fn move_earned_more(
    source_at_move: I80F48,
    source_later: I80F48,
    destination_at_move: I80F48,
    destination_later: I80F48,
) -> Option<bool> {
    // The rule is `destination_later / destination_at_move > source_later / source_at_move`.
    // Multiply both sides by the two indexes at the move, both positive, to remove the divisions.
    let destination_growth = destination_later.checked_mul(source_at_move)?;
    let source_growth = source_later.checked_mul(destination_at_move)?;
    Some(destination_growth > source_growth)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_move_earned_more_only_if_its_destination_outgrew_its_source() {
        let earned = |destination_later: I80F48| {
            let (one, two) = (I80F48::ONE, I80F48::from_num(2));
            move_earned_more(one, I80F48::from_num(1.0625), two, destination_later)
        };
        // The source grew 6.25%. A destination that grew 12.5% earned more.
        assert_eq!(earned(I80F48::from_num(2.25)), Some(true));
        // The same growth is not more, and the smallest step past it is.
        let level = I80F48::from_num(2.125);
        assert_eq!(earned(level), Some(false));
        assert_eq!(earned(level + I80F48::DELTA), Some(true));
        assert_eq!(earned(I80F48::from_num(2)), Some(false));

        // Indexes whose product does not fit the type are refused.
        let two = I80F48::from_num(2);
        assert_eq!(move_earned_more(two, two, I80F48::MAX, I80F48::MAX), None);
    }
}
