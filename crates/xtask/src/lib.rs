//! Developer tooling for the workspace a `.config/xtask.toml` describes.
//!
//! The library holds the checks the `xtask` binary and its tests share and re-exports the shared
//! readers from `gatekit`. It names no workspace: `config` reads every fact from the manifest.

#![forbid(unsafe_code)]

pub mod args_layout;
pub mod bench_check;
pub mod check;
mod cli;
pub mod command_table;
pub mod config;
pub mod doc_links;
pub mod doctor;
pub mod e2e_forward;
pub mod experiments;
mod git;
pub mod host_drift;
pub mod linux_check;
pub mod manifest;
pub mod merge;
pub mod merge_queue;
pub mod merge_spec;
pub mod merge_train;
pub mod notices;
pub mod precheck_output;
pub mod product_build;
pub mod readiness;
pub mod results;
pub mod run_log;
pub mod summary;
pub mod test_budget;
pub mod worktree_gc;
#[cfg(test)]
mod worktree_gc_tests;

pub use cli::{run, version_line};
pub use gatekit::{
    civil, container_common, find_root, fuzz_inventory, host_calibration, libtest, parse_table,
    read, tempdir, toml_error, toml_key_at,
};
