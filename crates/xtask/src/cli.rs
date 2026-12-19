//! The command line behind the `xtask` binary: [`run`] dispatches one command. The binary is a
//! thin call to it, and so is a workspace's own shim crate that depends on xtask at a tag.

#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "xtask is a command line tool whose output is its interface"
)]

use std::process::ExitCode;

use crate::check::{self, SystemRunner};
use crate::{doctor, e2e_forward, find_root, read, summary};

/// The workspace root, with its manifest (`.config/xtask.toml`) loaded and installed.
fn root() -> Result<std::path::PathBuf, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let root = find_root(&cwd)?;
    crate::config::install(crate::config::Config::load(&root)?);
    Ok(root)
}

/// Re-runs this command under `$TESTSLOT` when it is set; `None` means run directly.
fn under_testslot(args: &[String]) -> Result<Option<u8>, String> {
    let slot = std::env::var("TESTSLOT").ok();
    let wrapped = std::env::var_os("XTASK_UNDER_TESTSLOT").is_some();
    let this = std::env::current_exe().map_err(|e| e.to_string())?;
    let Some(command) = check::wrap_command(slot.as_deref(), wrapped, &this, args) else {
        return Ok(None);
    };
    let (program, rest) = command.split_first().ok_or("empty testslot command")?;
    let status = std::process::Command::new(program)
        .args(rest)
        .env("XTASK_UNDER_TESTSLOT", "1")
        .status()
        .map_err(|e| format!("{program}: {e}"))?;
    // A child killed by a signal has no code; report that as a setup error.
    Ok(Some(
        status
            .code()
            .and_then(|c| u8::try_from(c).ok())
            .unwrap_or(2),
    ))
}

/// `cargo xtask fuzz-soak <target>... [--seconds N]`: the named targets for N seconds each
/// (default 600) with the smoke's limits. Prints one line per finished target.
fn fuzz_soak(root: &std::path::Path, args: &[String]) -> Result<u8, String> {
    let mut targets = Vec::new();
    let mut seconds = 600;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--seconds" {
            seconds = iter
                .next()
                .and_then(|n| n.parse().ok())
                .ok_or("--seconds takes a whole number")?;
        } else {
            targets.push(arg.clone());
        }
    }
    for (target, wall) in crate::fuzz_inventory::soak(root, &targets, seconds)? {
        println!("fuzz-soak {target}: ok ({wall} s)");
    }
    Ok(0)
}

/// What `xtask --version` prints: the crate name and the version this build was cut from.
#[must_use]
pub fn version_line() -> String {
    format!("xtask {}", env!("CARGO_PKG_VERSION"))
}

fn dispatch(args: &[String]) -> Result<u8, String> {
    let ok = |passed: bool| u8::from(!passed);
    let command = args.first().map_or("", String::as_str);
    if matches!(command, "--version" | "-V") {
        println!("{}", version_line());
        return Ok(0);
    }
    if matches!(command, "--help" | "-h" | "help") {
        // Inside a workspace the help lists its forwarded commands too.
        drop(root());
        println!("{}", crate::command_table::help());
        return Ok(0);
    }
    if command == "fuzz-smoke"
        && args.len() == 1
        && let Some(code) = under_testslot(args)?
    {
        return Ok(code);
    }
    if command == "check" && args.get(1).map(String::as_str) == Some("linux") {
        return check::run_linux(args.get(2..).unwrap_or_default(), &root()?);
    }
    if command == "check"
        && let Some(tier @ ("pr" | "batch" | "heavy" | "base-red")) =
            args.get(1).map(String::as_str)
    {
        let rest = args.get(2..).unwrap_or_default();
        // A `--plan-only` run starts no step, so it takes no test slot.
        if !check::plan_only::requested(rest)
            && rest
                .iter()
                .all(|a| !a.starts_with("--") || check::is_known_flag(a))
            && let Some(code) = under_testslot(args)?
        {
            return Ok(code);
        }
        let mut runner = SystemRunner { root: root()? };
        let out = &mut std::io::stdout();
        // `check pr` and `check batch` write the structured run log (owner, Dec 17 2026).
        let logged = matches!(tier, "pr" | "batch");
        if logged {
            crate::run_log::open(&format!("check {tier}"), &runner.root, rest);
        }
        let result = match tier {
            "pr" => check::run_check(rest, &mut runner, out),
            "heavy" => check::run_heavy(rest, &mut runner, out),
            "base-red" => check::base_red::command(rest, &runner.root, out),
            _ => check::run_batch(rest, &mut runner, out),
        }
        .map(ok);
        if logged {
            crate::run_log::finish(&result);
        }
        return result;
    }
    if command == "precheck" {
        let rest = args.get(1..).unwrap_or_default();
        let mut runner = SystemRunner { root: root()? };
        crate::run_log::open("precheck", &runner.root, rest);
        // Lines stream to stdout as each step finishes; the failure line is also copied to
        // stderr, where a reader watching only the error stream finds it.
        let mut tee = crate::precheck_output::Tee::default();
        let result = check::run_precheck(rest, &mut runner, &mut tee);
        crate::run_log::finish(&result.clone().map(|passed| u8::from(!passed)));
        return crate::precheck_output::precheck_exit(result, &mut std::io::stderr())
            .map_err(|e| e.to_string());
    }
    if command == "host-drift" {
        return Ok(crate::host_drift::exit_code(
            args.get(1..).unwrap_or_default(),
        ));
    }
    if command == "worktree" {
        return Ok(crate::worktree_gc::exit_code(
            args.get(1..).unwrap_or_default(),
        ));
    }
    let root = root()?;
    if e2e_forward::forwards(command) {
        return e2e_forward::run(args);
    }
    match command {
        "build" if args.get(1).map(String::as_str) == Some("product") => {
            crate::product_build::command(args.get(2..).unwrap_or_default())
        }
        "fuzz-smoke" => crate::fuzz_inventory::smoke(&root).map(|()| 0),
        "fuzz" if args.get(1).map(String::as_str) == Some("sync") => {
            let fresh = !crate::fuzz_inventory::sync(&root)?;
            let state = if fresh { "already fresh" } else { "rewritten" };
            println!("fuzz sync: fuzz/Cargo.toml {state}");
            Ok(0)
        }
        "fuzz-soak" => fuzz_soak(&root, args.get(1..).unwrap_or_default()),
        "doctor" => {
            let lines = doctor::run_all(&root)?;
            for line in &lines {
                println!("{}", line.render());
            }
            Ok(ok(lines.iter().all(|l| l.status != doctor::Status::Fail)))
        }
        "notices" => {
            let flags = args.get(1..).unwrap_or_default();
            let check = match flags {
                [] => false,
                [flag] if flag == "--check" => true,
                _ => return Err("usage: cargo xtask notices [--check]".to_owned()),
            };
            let problems = crate::notices::run(&root, check)?;
            for p in &problems {
                eprintln!("notices: {p}");
            }
            Ok(ok(problems.is_empty()))
        }
        "command-table" => crate::command_table::command(&root, args.get(1..).unwrap_or_default()),
        "bench-check" => crate::bench_check::command(&root, args.get(1..).unwrap_or_default()),
        "merge" => crate::merge::exit_code(&root, args.get(1..).unwrap_or_default()),
        "results" => crate::results::command(&root, args.get(1..).unwrap_or_default()),
        "vet-summary" => {
            let lock = read(&root, "Cargo.lock")?;
            let vet = read(&root, "supply-chain/config.toml")?;
            println!("{}", summary::render(&lock, &vet));
            Ok(0)
        }
        other => Err(crate::command_table::unknown(other)),
    }
}

/// Runs one `xtask` command: `args` are the arguments after the program name. A leading `xtask`
/// is dropped, as `cargo xtask <cmd>` passes it to an installed `cargo-xtask`. The exit code is
/// the command's, or 2 after printing `xtask: <message>` on stderr for an error.
pub fn run<I: IntoIterator<Item = String>>(args: I) -> ExitCode {
    let mut args: Vec<String> = args.into_iter().collect();
    // Installed as `cargo-xtask`, `cargo xtask <cmd>` passes "xtask" first (xtask lives in its own
    // repository and a workspace runs a pinned build of it).
    if args.first().map(String::as_str) == Some("xtask") {
        args.remove(0);
    }
    match crate::precheck_output::exit_code(dispatch(&args), &mut std::io::stderr()) {
        Ok(code) => ExitCode::from(code),
        Err(_) => ExitCode::from(2),
    }
}
