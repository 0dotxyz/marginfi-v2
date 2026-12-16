//! Checks the `AnchorSerialize` derive, which this target gets from the type crate's `anchor`
//! feature. `type-crate/tests/borsh_arg_encoding.rs` checks the `borsh::BorshSerialize` derive.

include!("../../../type-crate/tests/fixtures/arg_encodings.rs");

#[test]
fn anchor_derive_matches_the_borsh_spec() {
    for (label, derived, expected) in encodings() {
        assert_eq!(derived, expected, "anchor derive disagrees for {label}");
    }
}
