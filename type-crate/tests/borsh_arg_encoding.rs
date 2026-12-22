//! Checks the `borsh::BorshSerialize` derive, which `ix_builders` uses without `anchor`.
//! `programs/marginfi/tests/sdk_arg_encoding.rs` checks the `AnchorSerialize` derive.

include!("fixtures/arg_encodings.rs");

#[test]
fn borsh_derive_matches_the_borsh_spec() {
    for (label, derived, expected) in encodings() {
        assert_eq!(derived, expected, "borsh derive disagrees for {label}");
    }
}
