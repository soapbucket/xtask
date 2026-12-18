//! Host readiness queries (`readiness = { ... }` on a `run` step): the workspace's own binary
//! says why a step cannot run on this host, such as a missing profiler or no pins for its
//! architecture. xtask never links that binary; it runs it with cargo from the workspace root.

use std::path::Path;
use std::process::Command;

use crate::config::Readiness;

/// The cargo program: the toolchain's own `$CARGO` under `cargo xtask`, else `cargo` on `PATH`.
fn cargo() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned())
}

/// Reads a reply: `{"reason": <text or null>}` and nothing else.
///
/// # Errors
///
/// Returns a message quoting the reply when it has another shape or an empty reason.
pub fn parse_reply(query: &str, reply: &str) -> Result<Option<String>, String> {
    let bad = || format!("{query}: bad reply {:?}", reply.trim());
    let value: serde_json::Value =
        serde_json::from_str(reply).map_err(|e| format!("{}: {e}", bad()))?;
    let object = value
        .as_object()
        .filter(|object| object.len() == 1)
        .ok_or_else(bad)?;
    match object.get("reason") {
        Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(reason)) if !reason.is_empty() => Ok(Some(reason.clone())),
        _ => Err(bad()),
    }
}

/// Runs `cargo run -q -p <package> -- --root <root> <query> [<file text>]` in `root` and reads
/// its reply: why the step does not run here, or `None` when it runs.
///
/// # Errors
///
/// Returns a message naming the query when cargo cannot start, the query fails or its reply is
/// bad.
pub fn reason(
    root: &Path,
    query: &Readiness,
    file: Option<&str>,
) -> Result<Option<String>, String> {
    let name = format!("{} {}", query.package, query.query);
    let out = Command::new(cargo())
        .args(["run", "-q", "-p", &query.package, "--", "--root"])
        .arg(root)
        .arg(&query.query)
        .args(file)
        .current_dir(root)
        // The gate's own build settings, so the query and the steps share one build.
        .envs(crate::config::active().gate.build_env_here())
        .output()
        .map_err(|e| format!("{name}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "{name}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let reply = String::from_utf8(out.stdout).map_err(|e| format!("{name}: not UTF-8: {e}"))?;
    parse_reply(&name, &reply)
}
