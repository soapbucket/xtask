//! `xtask::run`: the library entry point the binary and a workspace's shim crate call.

use std::process::ExitCode;

fn run(args: &[&str]) -> ExitCode {
    xtask::run(args.iter().map(|arg| (*arg).to_owned()))
}

#[test]
fn run_dispatches_like_the_binary() {
    assert_eq!(run(&["help"]), ExitCode::SUCCESS);
    // `cargo xtask <cmd>` passes a leading `xtask`, which `run` drops.
    assert_eq!(run(&["xtask", "help"]), ExitCode::SUCCESS);
}

#[test]
fn run_exits_2_for_an_unknown_command() {
    assert_eq!(run(&["no-such-command"]), ExitCode::from(2));
    assert_eq!(run(&["xtask", "no-such-command"]), ExitCode::from(2));
}

#[test]
fn version_prints_the_crate_version() -> Result<(), String> {
    assert_eq!(xtask::version_line(), "xtask 0.1.5");
    assert_eq!(run(&["--version"]), ExitCode::SUCCESS);
    for args in [&["--version"][..], &["-V"], &["xtask", "--version"]] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_xtask"))
            .args(args)
            .output()
            .map_err(|e| e.to_string())?;
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "xtask 0.1.5\n");
    }
    Ok(())
}
