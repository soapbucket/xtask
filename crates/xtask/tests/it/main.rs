//! Integration tests for the workspace layout and the doctor command. One binary per crate,
//! one module per area.

#![cfg(test)]
#![expect(
    clippy::panic_in_result_fn,
    reason = "tests return Result so ? reads cleanly and assert on the way; the lint stays denied in library code"
)]

mod build_flags;
mod check;
mod cli;

mod doc_links;
mod doctor;
mod e2e_forward;
mod fuzz_inventory;
mod guides;
mod linux_check;
mod merge;
mod merge_spec;
mod merge_train;
mod no_workspace_names;
mod notices;
mod precheck;
mod precheck_output;
mod results;
mod run_log;
mod step_args_manifest;
mod test_budget;
mod workspace;

use std::path::{Path, PathBuf};
use std::process::Command;

/// The root of the xtask repository, two levels above this crate. It holds `crates/xtask` and
/// `crates/gatekit` only.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(relative: &str) -> Result<String, String> {
    xtask::read(&root(), relative)
}

/// The crate directories under `<root>/crates/`, sorted.
fn crate_dirs(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root.join("crates"))
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.join("Cargo.toml").is_file())
        .collect();
    dirs.sort();
    Ok(dirs)
}

/// A `cargo` command run from the workspace `root` with the cargo that runs these tests.
fn cargo(root: &Path, args: &[&str]) -> Command {
    let program = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let mut command = Command::new(program);
    command.args(args).current_dir(root);
    command
}
