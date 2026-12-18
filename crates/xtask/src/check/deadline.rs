//! Step deadlines: each step's class and the environment override.

use std::time::Duration;

use super::Step;
use super::steps;

/// The deadline for program, experiment build, and cargo test steps.
#[must_use]
pub fn step_deadline(step: &Step) -> Option<Duration> {
    let raw = deadline_env(step).and_then(|env| std::env::var(env).ok());
    deadline_for(step, raw.as_deref())
}

/// Deadline class for `step`, read from `steps::SPECS`. Direct callers outside plan validation
/// (such as unit tests using synthetic program steps) keep the shell deadline when running a
/// non-cargo program.
fn deadline_spec(step: &Step) -> steps::Deadline {
    match steps::lookup(step.name) {
        Some(spec) => spec.deadline,
        None if step.program.is_some() => steps::Deadline::SHELL,
        None => steps::Deadline::NONE,
    }
}

/// The variable that overrides `step`'s deadline, when the step has one.
pub(super) fn deadline_env(step: &Step) -> Option<&'static str> {
    deadline_spec(step).env()
}

/// [`step_deadline`] with the override text passed in: a positive whole number of seconds, else
/// the default.
#[must_use]
pub fn deadline_for(step: &Step, raw: Option<&str>) -> Option<Duration> {
    let default = deadline_spec(step).default_secs()?;
    Some(Duration::from_secs(parse_override(raw).unwrap_or(default)))
}

/// The override text as seconds: a positive whole number, else `None`. The one rule behind both
/// [`deadline_for`] and [`override_warning`].
fn parse_override(raw: Option<&str>) -> Option<u64> {
    raw.and_then(|v| v.parse::<u64>().ok()).filter(|s| *s > 0)
}

/// The warning for a deadline override `deadline_for` will ignore: set, but not a positive whole
/// number of seconds (#2026). Unset is the normal case and says nothing.
#[must_use]
pub fn override_warning(name: &str, raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    if parse_override(Some(raw)).is_some() {
        return None;
    }
    Some(format!(
        "warning: {name}={raw:?} is not a positive whole number of seconds; using the default deadline"
    ))
}
