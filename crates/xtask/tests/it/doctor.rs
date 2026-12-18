//! `cargo xtask doctor` and the pin checks behind it.

use std::path::Path;

use xtask::doctor::{self, Status};

use super::{read, root};

/// The toolchain channel `rust-toolchain.toml` pins in the workspace at `root`.
fn channel(root: &Path) -> Result<String, String> {
    doctor::toolchain_channel(&xtask::read(root, "rust-toolchain.toml")?)
}

/// #6163: any installed version of each listed tool passes and is reported, and a missing tool
/// names its install command: `FAIL` for nextest, which the gate needs, and `warn` for the
/// optional ones, whose steps the gate skips.
#[test]
fn accepts_any_installed_version() -> Result<(), String> {
    let tools = include_str!("../../testdata/fixture/.config/tools.toml");
    let pr = doctor::tier_pins(tools, "pr")?;
    let mut names: Vec<&str> = pr.iter().map(|(t, _)| t.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        ["cargo-nextest", "cargo-vet", "taplo-cli", "typos-cli"]
    );
    let any = doctor::check_tools(tools, |_| Some("0.0.1".to_owned()));
    assert_eq!(any.len(), 8, "{any:?}");
    for line in &any {
        assert_eq!(line.status, Status::Ok, "{}", line.render());
        assert_eq!(line.render(), format!("ok {} 0.0.1", line.check));
    }
    let none = doctor::check_tools(tools, |_| None);
    for line in &none {
        let tool = line.check.strip_prefix("tool-").unwrap_or_default();
        let want = if tool == "cargo-nextest" {
            Status::Fail
        } else {
            Status::Warn
        };
        assert_eq!(line.status, want, "{}", line.render());
        assert_eq!(line.expected, xtask::check::install_command(tool));
    }
    // An entry outside a tier section is refused, so a flat file cannot dodge the tiers.
    let flat = doctor::check_tools("cargo-deny = \"*\"\n", |_| Some("0.20.2".to_owned()));
    assert_eq!(flat.first().map(|l| l.status), Some(Status::Fail));
    assert_eq!(
        flat.first().map(|l| l.found.as_str()),
        Some("untiered"),
        "{flat:?}"
    );
    Ok(())
}

/// The rustc release rule: on a named channel, at or above the floor passes and below it or no
/// version fails; a release channel still names its exact release (#6163).
#[test]
fn a_named_channel_checks_the_rust_version_floor() {
    assert!(doctor::at_least("1.100.0", "1.100"));
    assert!(doctor::at_least("1.101.2", "1.100"));
    assert!(doctor::at_least("1.102.0-nightly", "1.100"));
    assert!(!doctor::at_least("1.99.9", "1.100"));
    assert!(!doctor::at_least("stable", "1.100"));
    assert!(doctor::is_release("1.100.1"));
    assert!(!doctor::is_release("stable"));
    assert!(!doctor::is_release("1.100"));
    // A named channel compares rust-version with msrv only.
    assert_eq!(
        doctor::check_msrv("stable", "1.100", "1.100").status,
        Status::Ok
    );
    assert_eq!(
        doctor::check_msrv("stable", "1.100", "1.99").status,
        Status::Fail
    );
}

/// #6163: with the floating `nightly`, a dated nightly in the rustup list does not count as
/// installed.
#[test]
fn dated_nightly_does_not_satisfy_named_channel() {
    for listed in [
        "nightly-2026-10-13-x86_64-unknown-linux-gnu",
        "nightly-2026-10-13",
    ] {
        assert!(!doctor::toolchain_listed(listed, "nightly"), "{listed}");
        assert!(
            doctor::toolchain_listed(listed, "nightly-2026-10-13"),
            "{listed}"
        );
    }
    for listed in ["nightly", "nightly-aarch64-apple-darwin"] {
        assert!(doctor::toolchain_listed(listed, "nightly"), "{listed}");
    }
    assert!(!doctor::toolchain_listed(
        "nightly-2026-10-130-x86_64-unknown-linux-gnu",
        "nightly-2026-10-13"
    ));
}

#[test]
fn msrv_matches_pin() -> Result<(), String> {
    let cargo: toml::Table =
        toml::from_str(&read("Cargo.toml")?).map_err(|e| format!("Cargo.toml: {e}"))?;
    let clippy: toml::Table =
        toml::from_str(&read("clippy.toml")?).map_err(|e| format!("clippy.toml: {e}"))?;
    let rust_version = cargo
        .get("workspace")
        .and_then(|w| w.get("package"))
        .and_then(|p| p.get("rust-version"))
        .and_then(toml::Value::as_str)
        .ok_or("no rust-version")?;
    let msrv = clippy
        .get("msrv")
        .and_then(toml::Value::as_str)
        .ok_or("no msrv")?;
    let channel = channel(&root())?;
    let line = doctor::check_msrv(&channel, rust_version, msrv);
    assert_eq!(line.status, Status::Ok, "{}", line.render());
    assert_eq!(
        doctor::check_msrv("1.99.1", "1.98", "1.99").status,
        Status::Fail
    );
    assert_eq!(
        doctor::check_msrv("1.99.1", "1.99", "1.95").status,
        Status::Fail
    );
    assert_eq!(
        doctor::check_msrv("1.100.0", "1.99", "1.99").status,
        Status::Fail
    );
    Ok(())
}

#[test]
fn container_limits_are_exact() {
    const GIB: u64 = 1024 * 1024 * 1024;
    let line = |cpus: u64, bytes: u64| doctor::container_line(Ok(format!("{cpus} {bytes}"))).status;
    assert_eq!(line(4, 8 * GIB), Status::Ok);
    assert_eq!(line(3, 8 * GIB), Status::Warn);
    assert_eq!(line(4, 8 * GIB - 1), Status::Warn);
    assert_eq!(line(64, 64 * GIB), Status::Ok);
    assert_eq!(
        doctor::container_line(Err("none".to_owned())).status,
        Status::Warn
    );
    assert_eq!(
        doctor::container_line(Ok("garbage".to_owned())).status,
        Status::Warn
    );
    assert_eq!(
        doctor::container_line(Ok("4 8589934592".to_owned())).render(),
        "ok container 4 cpu 8192MiB >=4 cpu >=8192MiB"
    );
}
