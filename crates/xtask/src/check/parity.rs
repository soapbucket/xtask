//! The short gate of an xtask pin change. A diff that changes the file pinning the xtask build
//! the workspace runs (`paths.xtask_pin`) and nothing else but its companions
//! (`paths.xtask_pin_companions`) and the parity goldens (`paths.xtask_parity`) selects no crate:
//! `check pr` plans the clean-tree steps and one `xtask-parity` step. That step runs the pinned
//! build's `--plan-only` for the clean-tree `check pr`, `check pr --all` and `check batch` plans
//! and compares each, byte for byte, with its golden file. A pin change together with anything
//! else plans as it did before.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use super::Step;
use super::drive::{Kind, Plan};
use super::plan_pr::Out;
use crate::config::{self, Lane, PARITY_STEP, Role, StepDef, Tier};

/// The `--plan-only` runs the step compares, in the order of [`config::ParityGoldens::paths`].
pub(super) const PLANS: [(&str, &[&str]); 3] = [
    ("pr", &["check", "pr", "--plan-only", "--base", "HEAD"]),
    (
        "all",
        &["check", "pr", "--all", "--plan-only", "--base", "HEAD"],
    ),
    (
        "batch",
        &["check", "batch", "--plan-only", "--base", "HEAD"],
    ),
];

/// The skip note when the manifest names no goldens.
pub(super) const NO_GOLDENS: &str = "no parity goldens (paths.xtask_parity)";

/// Whether `changed` changes the xtask pin and nothing else but its companions and the parity
/// goldens.
pub(super) fn pin_only(changed: &[PathBuf]) -> bool {
    let paths = &config::active().paths;
    let pin = Path::new(&paths.xtask_pin);
    let goldens = paths
        .xtask_parity
        .as_ref()
        .map_or_default(config::ParityGoldens::paths);
    changed.iter().any(|path| path == pin)
        && changed.iter().all(|path| {
            path == pin
                || config::any_match(&paths.xtask_pin_companions, path)
                || goldens.iter().any(|golden| path == Path::new(golden))
        })
}

/// The built-in parity step: detached, `check pr` only, with the shell deadline. A manifest step
/// with `role = "xtask-parity"` replaces it.
pub(crate) fn builtin() -> &'static StepDef {
    static DEF: OnceLock<StepDef> = OnceLock::new();
    DEF.get_or_init(|| StepDef {
        name: PARITY_STEP.to_owned(),
        tier: [Tier::Pr].into(),
        lane: Lane::Detached,
        deadline: Some("shell".to_owned()),
        role: Some(Role::XtaskParity),
        ..StepDef::default()
    })
}

/// The planned parity step of `def`: its arguments are the golden paths, or it is skipped with
/// [`NO_GOLDENS`] when the manifest names none.
pub(super) fn planned(def: &'static StepDef) -> Out {
    let step = Step {
        name: def.name.as_str(),
        args: Vec::new(),
        target: None,
        rustdocflags: false,
        program: None,
    };
    match &config::active().paths.xtask_parity {
        Some(goldens) => Out::Step(Step {
            args: goldens.paths().map(str::to_owned).to_vec(),
            ..step
        }),
        None => Out::Plan(Plan {
            step,
            kind: Kind::Skip(NO_GOLDENS.to_owned()),
        }),
    }
}

/// The first line where `expected` and `actual` differ, counted from 1, with both lines (empty
/// past the end of either).
fn first_difference<'a>(expected: &'a str, actual: &'a str) -> Option<(usize, &'a str, &'a str)> {
    let (mut want, mut got) = (expected.lines(), actual.lines());
    for at in 1.. {
        match (want.next(), got.next()) {
            (None, None) => return None,
            (w, g) if w == g => {}
            (w, g) => return Some((at, w.unwrap_or_default(), g.unwrap_or_default())),
        }
    }
    None
}

/// Runs the parity step: this build's three clean-tree plans at `root`, each compared with the
/// golden its argument names. Every plan is compared, so one run reports every stale golden.
/// The child runs write their run log nowhere, so the gate's own log stays whole.
///
/// # Errors
///
/// Returns a message when this program cannot be found or a line cannot be written.
pub(super) fn run(root: &Path, step: &Step, diagnostics: &mut dyn Write) -> Result<bool, String> {
    let program = std::env::current_exe().map_err(|e| format!("{PARITY_STEP}: {e}"))?;
    let mut matched = true;
    let mut say = |line: String| writeln!(diagnostics, "{line}").map_err(|e| e.to_string());
    for ((kind, args), golden) in PLANS.iter().zip(&step.args) {
        let expected = match std::fs::read_to_string(root.join(golden)) {
            Ok(text) => text,
            Err(e) => {
                say(format!("{PARITY_STEP}: {kind}: cannot read {golden}: {e}"))?;
                matched = false;
                continue;
            }
        };
        let output = Command::new(&program)
            .args(*args)
            .current_dir(root)
            .env(config::env("RUN_LOG"), "/dev/null")
            .env_remove("TESTSLOT")
            .output()
            .map_err(|e| format!("{}: {e}", program.display()))?;
        let command = args.join(" ");
        if !output.status.success() {
            say(format!(
                "{PARITY_STEP}: {kind}: `xtask {command}` exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ))?;
            matched = false;
            continue;
        }
        let actual = String::from_utf8_lossy(&output.stdout);
        if actual == expected {
            say(format!(
                "{PARITY_STEP}: {kind}: `xtask {command}` matches {golden}"
            ))?;
            continue;
        }
        // Equal lines that still differ differ in the final newline, past the last line.
        let (at, want, got) = first_difference(&expected, &actual)
            .unwrap_or_else(|| (expected.lines().count() + 1, "", ""));
        say(format!(
            "{PARITY_STEP}: {kind}: `xtask {command}` differs from {golden} at line {at}\n  golden: {want}\n  plan:   {got}"
        ))?;
        matched = false;
    }
    Ok(matched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_difference_names_the_line_and_both_sides() {
        assert_eq!(first_difference("a\nb\n", "a\nb\n"), None);
        assert_eq!(first_difference("a\nb\n", "a\nc\n"), Some((2, "b", "c")));
        assert_eq!(
            first_difference("a\n", "a\nextra\n"),
            Some((2, "", "extra"))
        );
        assert_eq!(first_difference("a\nb\n", "a\n"), Some((2, "b", "")));
    }
}
