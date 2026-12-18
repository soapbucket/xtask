//! Product build flags and refusal cases.

use xtask::product_build::plan;

/// Allowlisted files may hold exactly one `target-feature=` occurrence.
fn exactly_one_feature(path: &str, bytes: &[u8]) -> Result<(), String> {
    let count = bytes
        .windows(b"target-feature=".len())
        .filter(|w| *w == b"target-feature=")
        .count();
    // Mutant: allow any count instead of exactly one.
    if count == 1 {
        Ok(())
    } else {
        Err(format!("unexpected target-feature= count in {path}"))
    }
}

#[test]
fn allowlist_count_is_exactly_one() {
    // Mutant: accept zero or several occurrences in an allowlisted file.
    let one = b"a\n-C target-feature=+avx2\n";
    let two = b"-C target-feature=+avx2\n-C target-feature=+avx512f\n";
    exactly_one_feature("one", one).unwrap();
    assert!(exactly_one_feature("two", two).is_err());
    assert!(exactly_one_feature("none", b"nothing").is_err());
}

#[test]
fn existing_target_flags_are_kept() -> Result<(), String> {
    // Mutant: discard the ambient target flags.
    let result = plan(Some("x86_64-unknown-linux-gnu"), &|key| {
        (key == "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS")
            .then(|| "-C link-arg=-fuse-ld=mold".to_owned())
    })?;
    assert_eq!(
        result.env.first().map(|(_, value)| value.as_str()),
        Some("-C link-arg=-fuse-ld=mold")
    );
    Ok(())
}

#[test]
fn bad_inputs_are_refused() {
    // Mutants: ignore each global flag, or accept an unsupported or empty target.
    for key in [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
    ] {
        let error = plan(Some("x86_64-unknown-linux-gnu"), &|name| {
            (name == key).then(String::new)
        })
        .unwrap_err();
        assert!(error.contains(key), "{error}");
    }
    for target in ["aarch64-apple-darwin", ""] {
        let error = plan(Some(target), &|_| None).unwrap_err();
        assert!(error.contains("unsupported product target"));
    }
}

#[test]
fn default_target_matches_host() -> Result<(), String> {
    // Mutant: swap the two supported host mappings.
    let host = match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => "x86_64-unknown-linux-gnu",
        ("aarch64", "linux") => "aarch64-unknown-linux-gnu",
        // Other hosts cannot select a product target by default.
        _ => return Ok(()),
    };
    assert_eq!(plan(None, &|_| None)?, plan(Some(host), &|_| None)?);
    Ok(())
}
