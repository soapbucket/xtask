//! `cargo xtask <moved command>` reaches the `e2e` binary through the built xtask binary (#3101).

use std::process::Command;

/// A directory removed on drop.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

#[expect(clippy::disallowed_methods, reason = "synchronous fixture setup")]
fn stub(body: &str) -> (Scratch, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = Scratch(std::env::temp_dir().join(format!(
        "xtask-ember-forward-{}-{nanos}",
        std::process::id()
    )));
    std::fs::create_dir_all(dir.path()).unwrap();
    let script = dir.path().join("cargo");
    std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (dir, script)
}

/// The cargo arguments `xtask` forwards for `args`: the common prefix, then the command line
/// after the `e2e` package separator.
fn forwarded_cargo_args(args: &[&str]) -> Vec<String> {
    let mut expected: Vec<String> = ["run", "--locked", "--quiet"].map(str::to_owned).to_vec();
    if !cfg!(debug_assertions) {
        expected.push("--release".to_owned());
    }
    expected.extend(["-p", "ember", "--"].map(str::to_owned));
    expected.extend(args.iter().copied().map(str::to_owned));
    expected
}

/// Runs the xtask binary with `args` through a stub cargo that records its argv and exits with
/// `exit`; returns the exit code and the arguments cargo received.
fn run_forwarded(args: &[&str], exit: u8) -> (Option<i32>, Vec<String>) {
    let (dir, script) = stub(&format!(
        "printf '%s\\n' \"$@\" > \"$ARGV_FILE\"; exit {exit}"
    ));
    let argv = dir.path().join("argv");
    let status = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(args)
        .env("CARGO", script)
        .env("ARGV_FILE", &argv)
        .current_dir(super::root())
        .status()
        .unwrap();
    let recorded = std::fs::read_to_string(argv)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    (status.code(), recorded)
}

#[test]
fn forwarded_arguments_and_exit_code_are_preserved() {
    let (code, argv) = run_forwarded(&["demo", "no-such-demo"], 3);
    assert_eq!(code, Some(3));
    assert_eq!(argv, forwarded_cargo_args(&["demo", "no-such-demo"]));
}

#[test]
fn signaled_forwarded_command_exits_with_setup_error() {
    let (_dir, script) = stub("kill -9 $$");
    let status = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["demo", "no-such-demo"])
        .env("CARGO", script)
        .current_dir(super::root())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(2));
}

#[test]
fn fault_scan_forwards_its_window_argument() {
    let (code, argv) = run_forwarded(&["fault-scan", "--window", "unknown"], 0);
    assert_eq!(code, Some(0));
    assert_eq!(
        argv,
        forwarded_cargo_args(&["fault-scan", "--window", "unknown"])
    );
}

#[test]
fn host_probe_forwards_with_release_even_from_debug_xtask() {
    let (dir, script) = stub("printf '%s\\n' \"$@\" > \"$ARGV_FILE\"; exit 0");
    let argv = dir.path().join("argv");
    let status = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["host-probe", "--out", "probe.json"])
        .env("CARGO", script)
        .env("ARGV_FILE", &argv)
        .current_dir(super::root())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(0));
    assert_eq!(
        std::fs::read_to_string(argv)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        vec![
            "run",
            "--locked",
            "--quiet",
            "--release",
            "-p",
            "ember",
            "--",
            "host-probe",
            "--out",
            "probe.json",
        ]
    );
}
