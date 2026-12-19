//! A manifest in the step-args layout loads in every command that reads the manifest (#26: a
//! layout manifest that set `paths.command_page` failed every command). The fixture,
//! `testdata/step-args/xtask.toml`, is made up and sets every key the layout accepts, which a
//! test here checks against the loader's own key lists.
//!
//! Each command runs the built binary in a scratch workspace that holds only the manifest, a
//! toolchain file and one commit, with a stub `cargo` that records its arguments and exits 0,
//! so no command builds anything. A command may fail for a missing file; it must never print a
//! manifest error (`.config/xtask.toml: ...`) or name a manifest key that is not set.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The made-up manifest.
const MANIFEST: &str = include_str!("../../testdata/step-args/xtask.toml");

/// Every command that reads the manifest, as `cargo xtask` arguments.
const COMMANDS: &[&[&str]] = &[
    &["--help"],
    &["check", "pr", "--plan-only"],
    &["check", "pr", "--plan-only", "--all"],
    &["check", "pr", "--plan-only", "--train"],
    &["check", "pr", "--rules"],
    &["check", "batch", "--plan-only", "--base", "HEAD"],
    &["check", "heavy"],
    &["check", "base-red", "--base", "HEAD"],
    &["precheck"],
    &["command-table", "--check"],
    &["doctor"],
    &["notices", "--check"],
    &["vet-summary"],
    &["fuzz-smoke"],
    &["fuzz", "sync"],
    &["build", "product", "--print"],
    &["bench-check", "--body", "body.md"],
];

/// A directory removed on drop.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<(), String> {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

/// The scratch workspace and the stub `cargo` directory, which goes first on `PATH`.
#[expect(clippy::disallowed_methods, reason = "synchronous fixture setup")]
fn workspace() -> Result<Scratch, String> {
    use std::os::unix::fs::PermissionsExt as _;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let dir = Scratch(
        std::env::temp_dir().join(format!("xtask-step-args-{}-{nanos}", std::process::id())),
    );
    let root = dir.0.join("repo");
    let bin = dir.0.join("bin");
    for path in [root.join(".config"), bin.clone()] {
        std::fs::create_dir_all(path).map_err(|e| e.to_string())?;
    }
    let write = |path: PathBuf, text: &str| std::fs::write(path, text).map_err(|e| e.to_string());
    write(root.join(".config/xtask.toml"), MANIFEST)?;
    write(
        root.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"stable\"\n",
    )?;
    write(root.join("body.md"), "No numbers.\n")?;
    let cargo = bin.join("cargo");
    write(
        cargo.clone(),
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"${ARGV_FILE:-/dev/null}\"\nexit 0\n",
    )?;
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())?;
    git(&root, &["init", "-q"])?;
    git(&root, &["add", "-A"])?;
    git(&root, &["commit", "-qm", "fixture"])?;
    git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
    Ok(dir)
}

/// Runs the binary with `args` in the scratch workspace; returns stdout and stderr together.
fn run(dir: &Scratch, args: &[&str], argv: Option<&Path>) -> Result<String, String> {
    let bin = dir.0.join("bin");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![bin.clone()];
    paths.extend(std::env::split_paths(&path));
    let mut command = Command::new(env!("CARGO_BIN_EXE_xtask"));
    command
        .args(args)
        .current_dir(dir.0.join("repo"))
        .env("CARGO", bin.join("cargo"))
        .env(
            "PATH",
            std::env::join_paths(paths).map_err(|e| e.to_string())?,
        )
        .env_remove("TESTSLOT")
        .env_remove("XTASK_MANIFEST");
    if let Some(argv) = argv {
        command.env("ARGV_FILE", argv);
    }
    let out = command.output().map_err(|e| e.to_string())?;
    Ok(format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    ))
}

/// The lines of `text` that report a manifest problem.
fn manifest_errors(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| {
            line.contains(".config/xtask.toml:")
                || line.contains("unknown field")
                || line.contains("is not set")
        })
        .collect()
}

#[test]
fn the_manifest_parses_and_keeps_every_schema_one_key() {
    let config = xtask::config::Config::parse(MANIFEST).unwrap_or_else(|why| panic!("{why}"));
    assert_eq!(
        config.paths.command_page.as_deref(),
        Some("docs/commands.md")
    );
    assert_eq!(
        config.paths.link_allowlist.as_deref(),
        Some("docs/link-allowlist.txt")
    );
    assert_eq!(config.paths.experiments.as_deref(), Some("labs"));
    assert_eq!(config.repo.env_prefix, "MEADOW");
    assert_eq!(config.packages.cache_sibling_walkers, ["fable"]);
    assert_eq!(config.gate.lint_cache_gib, Some(8));
    let forward = config.forward.as_ref().map(|f| f.release.clone());
    assert_eq!(forward, Some(vec!["host-probe".to_owned()]));
    assert_eq!(config.results.covered, ["labs/*/results"]);
    assert!(
        config
            .steps
            .iter()
            .any(|step| step.name == "demo" && step.fetch_results)
    );
    assert!(!config.steps.is_empty());
}

/// The keys set in `table`, or in every table of `array`.
fn set_keys(value: Option<&toml::Value>) -> Vec<String> {
    match value {
        Some(toml::Value::Table(table)) => table.keys().cloned().collect(),
        Some(toml::Value::Array(rows)) => rows
            .iter()
            .filter_map(toml::Value::as_table)
            .flat_map(|t| t.keys().cloned())
            .collect(),
        _ => Vec::new(),
    }
}

#[test]
fn the_manifest_sets_every_key_the_layout_accepts() -> Result<(), String> {
    let top: toml::Table = toml::from_str(MANIFEST).map_err(|e| e.to_string())?;
    let steps = top.get("step");
    let args: Vec<toml::Value> = steps
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|step| step.get("args"))
        .filter_map(toml::Value::as_array)
        .flatten()
        .cloned()
        .collect();
    let deadlines: Vec<toml::Value> = top
        .get("deadlines")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|t| t.values().cloned())
        .collect();
    let accepted = xtask::args_layout::accepted_keys();
    assert!(accepted.len() > 10, "{accepted:?}");
    let mut missing = Vec::new();
    for (table, keys) in &accepted {
        let set = match table.as_str() {
            "" => top.keys().cloned().collect(),
            "step" => set_keys(steps),
            "step.args" => set_keys(Some(&toml::Value::Array(args.clone()))),
            "deadlines.*" => set_keys(Some(&toml::Value::Array(deadlines.clone()))),
            name => set_keys(top.get(name)),
        };
        for key in keys {
            if !set.iter().any(|k| k == key) {
                missing.push(format!("{table}.{key}"));
            }
        }
    }
    assert!(missing.is_empty(), "the fixture does not set {missing:?}");
    Ok(())
}

#[test]
fn every_command_loads_the_manifest() -> Result<(), String> {
    let dir = workspace()?;
    let mut problems = Vec::new();
    for args in COMMANDS {
        let text = run(&dir, args, None)?;
        for line in manifest_errors(&text) {
            problems.push(format!("{args:?}: {line}"));
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
    Ok(())
}

#[test]
fn every_forwarded_command_reaches_its_package() -> Result<(), String> {
    let config = xtask::config::Config::parse(MANIFEST)?;
    let forward = config
        .forward
        .as_ref()
        .ok_or("the manifest forwards nothing")?;
    let dir = workspace()?;
    let argv = dir.0.join("argv");
    assert!(!forward.commands.is_empty());
    for command in &forward.commands {
        let name = command.name();
        let text = run(&dir, &[name, "--x"], Some(&argv))?;
        assert!(manifest_errors(&text).is_empty(), "{name}: {text}");
        let recorded = std::fs::read_to_string(&argv).map_err(|e| format!("{name}: {e}"))?;
        let recorded: Vec<&str> = recorded.lines().collect();
        let package = command.package.as_deref().unwrap_or(&forward.package);
        let at = recorded
            .iter()
            .position(|a| *a == "-p")
            .ok_or_else(|| format!("{name}: no -p in {recorded:?}"))?;
        assert_eq!(recorded.get(at + 1), Some(&package), "{name}: {recorded:?}");
        assert_eq!(
            recorded.get(at + 2..),
            Some(&["--", name, "--x"][..]),
            "{name}"
        );
    }
    Ok(())
}
