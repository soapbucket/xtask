//! `cargo xtask notices`: regenerates `THIRD_PARTY_NOTICES.md` with cargo-about.
//!
//! `about.toml` and `about.hbs` at the repository root say what goes in the file. `check pr` runs
//! `cargo xtask notices --check`, which regenerates into a scratch file and compares.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The file at the repository root.
pub const NOTICES_FILE: &str = "THIRD_PARTY_NOTICES.md";

/// The manifest cargo-about starts from. It is the shipped binary, whose dependency tree covers the
/// default members, so fuzz-only crates stay out. A workspace-root run would add every member.
fn product_manifest() -> Result<String, String> {
    let product = crate::config::active()
        .product
        .as_ref()
        .ok_or_else(|| format!("{}: notices needs a [product]", crate::config::FILE))?;
    Ok(format!("{}/Cargo.toml", product.dir))
}

/// The one-line fix for a missing cargo-about. No release is pinned (#6163): a newer one that
/// renders the file differently shows as a stale file, fixed by regenerating it.
#[must_use]
pub fn install_hint() -> String {
    "cargo install --locked cargo-about --features cli".to_owned()
}

/// Compares the committed file with a fresh one.
///
/// # Errors
///
/// Returns the one-line fix when the two differ.
pub fn compare(committed: &str, fresh: &str) -> Result<(), String> {
    if committed == fresh {
        Ok(())
    } else {
        Err(format!("{NOTICES_FILE} is stale: run cargo xtask notices"))
    }
}

/// True when `output` is a `cargo about --version` line, whatever the release.
fn is_cargo_about(output: &str) -> bool {
    output
        .trim()
        .strip_prefix("cargo-about ")
        .is_some_and(|version| crate::doctor::first_version(version).is_some())
}

/// Writes the notices for the workspace at `root` to `out`, from the local registry only.
///
/// # Errors
///
/// Returns a message with the install command when cargo-about is missing, or the tool's own
/// error when generation fails.
pub fn generate(root: &Path, out: &Path) -> Result<(), String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let missing = || {
        format!(
            "tool cargo-about not installed; install: {}",
            install_hint()
        )
    };
    let version = Command::new(&cargo)
        .args(["about", "--version"])
        .current_dir(root)
        .output()
        .map_err(|e| format!("{cargo}: {e}"))?;
    if !version.status.success() || !is_cargo_about(&String::from_utf8_lossy(&version.stdout)) {
        return Err(missing());
    }
    let manifest = product_manifest()?;
    let output = Command::new(&cargo)
        .args([
            "about",
            "generate",
            "--locked",
            "--offline",
            "--fail",
            "--manifest-path",
            &manifest,
            "about.hbs",
            "-o",
        ])
        .arg(out)
        .current_dir(root)
        .output()
        .map_err(|e| format!("{cargo}: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "cargo about generate failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// Removes its path on drop, so a failed compare leaves no scratch file.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        // Best effort: a file that is already gone is the goal.
        drop(std::fs::remove_file(&self.0));
    }
}

/// Runs `cargo xtask notices` (`check` false: write the file) or `notices --check` (compare).
/// Returns the problems found: empty when the file was written or is current.
///
/// # Errors
///
/// Returns a message when generation or a file operation fails.
pub fn run(root: &Path, check: bool) -> Result<Vec<String>, String> {
    if !check {
        generate(root, &root.join(NOTICES_FILE))?;
        return Ok(Vec::new());
    }
    let scratch =
        Scratch(std::env::temp_dir().join(format!("xtask-notices-{}.md", std::process::id())));
    generate(root, &scratch.0)?;
    let fresh =
        std::fs::read_to_string(&scratch.0).map_err(|e| format!("{}: {e}", scratch.0.display()))?;
    Ok(compare(&crate::read(root, NOTICES_FILE)?, &fresh)
        .err()
        .into_iter()
        .collect())
}

#[cfg(test)]
mod tests {
    use super::is_cargo_about;

    #[test]
    fn any_cargo_about_version_is_accepted() {
        for release in [
            "cargo-about 0.9.3\n",
            "cargo-about 0.9.4\n",
            "cargo-about 0.10.0",
        ] {
            assert!(is_cargo_about(release), "{release}");
        }
    }

    /// Only a `cargo-about <release>` line passes: no output, an error or a bare name does not.
    #[test]
    fn only_the_pinned_cargo_about_release_is_accepted() {
        assert!(!is_cargo_about(""));
        assert!(!is_cargo_about("error: no such command: `about`"));
        assert!(!is_cargo_about("cargo-about"));
        assert!(!is_cargo_about("cargo-deny 0.9.3"));
    }
}
