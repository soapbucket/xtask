//! `THIRD_PARTY_NOTICES.md`: the crate set, the stale compare and the image copy.

use xtask::notices::{compare, install_hint};

#[test]
fn compare_accepts_identical_text_and_names_the_fix_for_a_difference() {
    assert_eq!(compare("same\n", "same\n"), Ok(()));
    assert_eq!(
        compare("committed\n", "fresh\n"),
        Err("THIRD_PARTY_NOTICES.md is stale: run cargo xtask notices".to_owned())
    );
    // One crate dropped from the file is a difference, not a prefix match.
    assert!(compare("- a 1.0.0\n", "- a 1.0.0\n- b 2.0.0\n").is_err());
    assert!(compare("", "x").is_err());
}

#[test]
fn install_hint_pins_the_cargo_about_release_used_for_the_file() {
    assert_eq!(
        install_hint(),
        "cargo install --locked cargo-about --features cli"
    );
}
