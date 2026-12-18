//! `--plan-only` for `check pr` and `check batch`: the planned steps as JSON lines on stdout, in
//! plan order, and nothing run. A workspace's shadow check diffs this output between two xtask
//! versions, so every line depends only on the plan: no clock, host, path or environment.
//!
//! Each line is one object with these keys, always in this order:
//!
//! - `label`: the step label the result lines and `--only` use (`name` or `name target`).
//! - `tier`: `pr:light` or `pr:full` for `check pr` (the planner's tier), `rules` for
//!   `check pr --rules`, `batch` for `check batch`.
//! - `lane`: `chain`, `beside` or `detached`: where the driver would run it.
//! - `status`: `run`, `held`, `skipped`, `missing` or `deferred`; only `run` steps would start.
//!   A `deferred` step is one a plain `check pr` leaves to `check batch`; those lines come after
//!   the plan, in plan order.
//! - `command`: the program and its arguments, after any `NAME=value` environment the step sets
//!   itself. An in-process step reads `xtask-in-process <name> <args>...`.
//! - `note`: the skip reason, the missing tool message or `deferred to batch`, else `null`.

use std::io::Write;

use serde::Serialize;

use super::Step;
use super::drive::{Kind, Plan};
use super::select::step_label;
use super::steps as spec;
use crate::config::Lane;

/// The flag that prints the plan instead of running it.
pub const FLAG: &str = "--plan-only";

/// Whether the `check` arguments ask for the plan only, so `main` runs it directly rather than
/// under `$TESTSLOT`: it starts no step and needs no slot.
#[must_use]
pub fn requested(args: &[String]) -> bool {
    args.iter().any(|arg| arg == FLAG)
}

#[derive(Serialize)]
struct Line<'a> {
    label: String,
    tier: &'a str,
    lane: &'static str,
    status: &'static str,
    command: Vec<String>,
    note: Option<&'a str>,
}

const fn lane_word(lane: Lane) -> &'static str {
    match lane {
        Lane::Chain => "chain",
        Lane::Beside => "beside",
        Lane::Detached => "detached",
    }
}

/// The command a step runs, in the environment-prefixed form described in the module docs.
fn command(step: &Step) -> Vec<String> {
    let spec = spec::lookup(step.name);
    let mut words = Vec::new();
    if step.rustdocflags {
        words.push("RUSTDOCFLAGS=-D warnings".to_owned());
    }
    if spec.is_some_and(|spec| spec.in_process.is_some()) {
        words.push("xtask-in-process".to_owned());
        words.push(step.name.to_owned());
    } else {
        if step.program.is_none()
            && let Some(dir) = spec.and_then(|spec| spec.target_dir)
        {
            words.push(format!("CARGO_TARGET_DIR=target/{dir}"));
        }
        words.push(step.program.unwrap_or("cargo").to_owned());
    }
    words.extend(step.args.iter().cloned());
    words
}

/// The lane the manifest gives a step.
fn spec_lane(step: &Step) -> Lane {
    spec::lookup(step.name).map_or(Lane::Chain, |spec| spec.lane)
}

/// Writes one JSON line per plan, in plan order, then one `deferred` line per step in `deferred`.
///
/// # Errors
///
/// Returns a message when a line cannot be encoded or written.
pub(super) fn write(
    plans: &[Plan],
    deferred: &[Step],
    tier: &str,
    out: &mut dyn Write,
) -> Result<(), String> {
    let deferred = deferred
        .iter()
        .map(|step| (step, spec_lane(step), "deferred", Some("deferred to batch")));
    let planned = plans.iter().map(|plan| {
        let spec_lane = spec_lane(&plan.step);
        let (lane, status, note) = match &plan.kind {
            Kind::Run => (Lane::Chain, "run", None),
            Kind::Beside => (Lane::Beside, "run", None),
            Kind::Detached => (Lane::Detached, "run", None),
            Kind::Held => (spec_lane, "held", None),
            Kind::Skip(reason) => (spec_lane, "skipped", Some(reason.as_str())),
            Kind::Missing(message) => (spec_lane, "missing", Some(message.as_str())),
        };
        (&plan.step, lane, status, note)
    });
    for (step, lane, status, note) in planned.chain(deferred) {
        let line = Line {
            label: step_label(step),
            tier,
            lane: lane_word(lane),
            status,
            command: command(step),
            note,
        };
        let json = serde_json::to_string(&line).map_err(|e| e.to_string())?;
        writeln!(out, "{json}").map_err(|e| e.to_string())?;
    }
    Ok(())
}
