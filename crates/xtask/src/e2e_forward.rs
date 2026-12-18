//! Commands a workspace binary runs. `cargo xtask <command>` runs
//! `cargo run -p <package> -- <command>` for each command the manifest's `[forward]` table lists,
//! so every CLI call, script and doc keeps working while the gate runner needs no workspace crate.

use std::process::Command;

use crate::config;

/// True when the manifest forwards `command`.
#[must_use]
pub fn forwards(command: &str) -> bool {
    !command.is_empty() && config::active().forwarded().contains(&command)
}

/// True when `args` names a forwarded command the manifest always builds in release.
fn requires_release(args: &[String]) -> bool {
    let Some(command) = args.first() else {
        return false;
    };
    config::active()
        .forward
        .as_ref()
        .is_some_and(|f| f.release.contains(command))
}

/// The cargo arguments that run `args` (command first) in the forwarded package, in the release
/// profile when `release` is set (an xtask built with `--release` forwards a release build) or
/// when the manifest lists the command under `forward.release`.
#[must_use]
pub fn cargo_args(args: &[String], release: bool) -> Vec<String> {
    let mut out: Vec<String> = ["run", "--locked", "--quiet"].map(str::to_owned).to_vec();
    if release || requires_release(args) {
        out.push("--release".to_owned());
    }
    if let Some(forward) = &config::active().forward {
        let own = args.first().and_then(|name| {
            forward
                .commands
                .iter()
                .find(|c| c.name() == name)
                .and_then(|c| c.package.clone())
        });
        out.extend([
            "-p".to_owned(),
            own.unwrap_or_else(|| forward.package.clone()),
        ]);
    }
    out.push("--".to_owned());
    out.extend(args.iter().cloned());
    out
}

/// Runs `args` through `cargo run -p <package>` and returns its exit code; a child killed by a
/// signal reports 2, as a setup error.
///
/// # Errors
///
/// A message when cargo cannot start.
pub fn run(args: &[String]) -> Result<u8, String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let status = Command::new(&cargo)
        .args(cargo_args(args, !cfg!(debug_assertions)))
        .status()
        .map_err(|e| format!("{}: {e}", cargo.to_string_lossy()))?;
    Ok(status
        .code()
        .and_then(|c| u8::try_from(c).ok())
        .unwrap_or(2))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package() -> String {
        config::active()
            .forward
            .as_ref()
            .map(|f| f.package.clone())
            .unwrap()
    }

    #[test]
    fn forwards_exactly_the_listed_commands() {
        let listed = config::active().forwarded();
        assert_ne!(listed.len(), 0);
        for command in listed {
            assert!(forwards(command), "{command}");
        }
        for command in ["check", "merge", "precheck", "doctor", "demos", ""] {
            assert!(!forwards(command), "{command}");
        }
    }

    #[test]
    fn cargo_args_keep_the_command_line_after_the_separator() {
        let args = ["demo", "m2", "--docs", "10"].map(str::to_owned);
        assert_eq!(
            cargo_args(&args, false).join(" "),
            format!("run --locked --quiet -p {} -- demo m2 --docs 10", package())
        );
    }

    #[test]
    fn a_release_xtask_forwards_a_release_build() {
        let args = ["baseline".to_owned()];
        assert_eq!(
            cargo_args(&args, true).join(" "),
            format!(
                "run --locked --quiet --release -p {} -- baseline",
                package()
            )
        );
    }

    #[test]
    fn a_release_command_always_forwards_a_release_build() {
        let args = ["host-probe", "--out", "cal.json"].map(str::to_owned);
        assert_eq!(
            cargo_args(&args, false).join(" "),
            format!(
                "run --locked --quiet --release -p {} -- host-probe --out cal.json",
                package()
            )
        );
    }

    #[test]
    fn the_forwarded_package_is_a_fixture_member() {
        let manifest = include_str!("../testdata/fixture/Cargo.toml");
        assert!(manifest.contains(&package()), "{manifest}");
    }
}
