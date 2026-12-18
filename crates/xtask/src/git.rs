//! The one `git` runner the xtask modules share.

use std::path::Path;
use std::process::Command;

/// Runs `git <args>` in `root` and returns its stdout.
///
/// # Errors
///
/// Returns a message naming the command when git cannot start or exits non-zero; the message
/// carries git's trimmed stderr.
pub(crate) fn run(root: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git {}: {}", args.join(" "), stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
