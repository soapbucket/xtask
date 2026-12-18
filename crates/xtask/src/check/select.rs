//! Step selection over a computed plan.

use super::{Plan, Step, USAGE};

/// Which planned steps `check pr` runs. A name matches a step whose printed label (`<name>` or
/// `<name> <target>`, as in `step <label>: ok`) equals it, and every step whose label starts with
/// `<name> `: `build-compile` names each per-crate `build-compile` step, `build-compile node` one.
/// The whole plan (diff, scope, tier, mutants base) is computed first and then filtered, so a
/// selected step gets the same inputs as in a full gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    /// Every planned step: the full gate.
    Every,
    /// `--only`: the steps these names match.
    Only(Vec<String>),
    /// `--except`: every planned step these names do not match, so a caller that splits the gate
    /// needs no static list of the other half (#3525).
    Except(Vec<String>),
    /// `--from`: the first step this name matches and every step after it in plan order.
    From(String),
}

/// A selection that ran part of the plan: the full plan's size, the flags the `partial:` line
/// names, and the `note:` lines printed before the steps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Partial {
    pub(super) total: usize,
    pub(super) flags: &'static str,
    pub(super) notes: Vec<String>,
}

/// Splits one comma separated step list, refusing an empty name.
fn step_names(flag: &str, list: &str) -> Result<Vec<String>, String> {
    let names: Vec<String> = list.split(',').map(|n| n.trim().to_owned()).collect();
    if names.iter().any(String::is_empty) {
        return Err(format!("{flag}: empty step name in `{list}`\n{USAGE}"));
    }
    Ok(names)
}

/// The usage error for `--except` beside `--only` or `--from`.
fn except_mixed() -> String {
    format!("--except cannot be combined with --only or --from\n{USAGE}")
}

impl Selection {
    /// Adds one `--only` list (comma separated; the flag may repeat).
    pub(super) fn add_only(&mut self, list: &str) -> Result<(), String> {
        let names = step_names("--only", list)?;
        match self {
            Self::Every => *self = Self::Only(names),
            Self::Only(known) => known.extend(names),
            Self::Except(_) => return Err(except_mixed()),
            Self::From(_) => return Err(format!("--only and --from cannot be combined\n{USAGE}")),
        }
        Ok(())
    }

    /// Adds one `--except` list (comma separated; the flag may repeat).
    pub(super) fn add_except(&mut self, list: &str) -> Result<(), String> {
        let names = step_names("--except", list)?;
        match self {
            Self::Every => *self = Self::Except(names),
            Self::Except(known) => known.extend(names),
            Self::Only(_) | Self::From(_) => return Err(except_mixed()),
        }
        Ok(())
    }

    /// Sets the `--from` step.
    pub(super) fn set_from(&mut self, name: &str) -> Result<(), String> {
        let name = name.trim();
        match self {
            _ if name.is_empty() => Err(format!("--from: empty step name\n{USAGE}")),
            Self::Every => {
                *self = Self::From(name.to_owned());
                Ok(())
            }
            Self::From(_) => Err(format!("--from given twice\n{USAGE}")),
            Self::Only(_) => Err(format!("--only and --from cannot be combined\n{USAGE}")),
            Self::Except(_) => Err(except_mixed()),
        }
    }

    /// Whether an `--only` name or the `--from` name selects the step printed as `label`.
    pub(super) fn picks(&self, label: &str) -> bool {
        match self {
            Self::Only(names) => names.iter().any(|n| label_matches(label, n)),
            Self::From(name) => label_matches(label, name),
            Self::Every | Self::Except(_) => false,
        }
    }

    /// Whether a `--plan-only` run lists the step printed as `label` that a plain `check pr`
    /// deferred to the batch: every one for the whole plan, those not excluded under `--except`.
    /// An `--only` or `--from` run names its slice, and a deferred step it names is planned.
    pub(super) fn lists_deferred(&self, label: &str) -> bool {
        match self {
            Self::Every => true,
            Self::Except(names) => !names.iter().any(|n| label_matches(label, n)),
            Self::Only(_) | Self::From(_) => false,
        }
    }

    /// Keeps the plans this selection names, in plan order, with the [`Partial`] record when the
    /// selection is partial. A kept `test-budget` keeps `test`, whose report it reads; under
    /// `--except`, an excluded `test` excludes `test-budget` instead, with a note, so the other
    /// half of a split gate does not run `test` again. A planned `test-lane-mock` follows the
    /// resulting `test` selection unless it is explicitly selected or excluded on its own.
    ///
    /// # Errors
    ///
    /// An `--only` or `--from` name that matches no planned step: the usage error lists the
    /// plan's step names. An `--except` name that matches none only adds a note.
    pub(super) fn apply(&self, plans: Vec<Plan>) -> Result<(Vec<Plan>, Option<Partial>), String> {
        self.apply_keeping(plans, &[])
    }

    /// [`Selection::apply`], where each `(step, build)` pair in `builds` also keeps the step named
    /// `build` whenever a step named `step` is kept, with a note when the selection left it out.
    /// `check batch` passes its release builds (#4955): `--from test-mid-size-pins` on a fresh
    /// host otherwise drops `build-mid-size-pins`, and the pins step compiles cold inside its test
    /// deadline. An `--except` that names the build is overridden the same way, as the step
    /// cannot run without it.
    ///
    /// # Errors
    ///
    /// As [`Selection::apply`].
    pub(super) fn apply_keeping(
        &self,
        plans: Vec<Plan>,
        builds: &[(&str, &str)],
    ) -> Result<(Vec<Plan>, Option<Partial>), String> {
        let labels: Vec<String> = plans.iter().map(|p| step_label(&p.step)).collect();
        let mut notes = Vec::new();
        let mut keep: Vec<bool> = match self {
            Self::Every => return Ok((plans, None)),
            Self::Only(names) => {
                let unknown = names
                    .iter()
                    .find(|n| !labels.iter().any(|l| label_matches(l, n)));
                if let Some(name) = unknown {
                    return Err(unknown_step(name, &plans));
                }
                labels
                    .iter()
                    .map(|l| names.iter().any(|n| label_matches(l, n)))
                    .collect()
            }
            Self::Except(names) => {
                for name in names {
                    if !labels.iter().any(|l| label_matches(l, name)) {
                        notes.push(format!("note: --except {name} matches no planned step"));
                    }
                }
                let mut keep: Vec<bool> = labels
                    .iter()
                    .map(|l| !names.iter().any(|n| label_matches(l, n)))
                    .collect();
                let dropped: Vec<Step> = plans
                    .iter()
                    .zip(&keep)
                    .filter(|(_, kept)| !**kept)
                    .map(|(plan, _)| plan.step.clone())
                    .collect();
                for (plan, kept) in plans.iter().zip(keep.iter_mut()) {
                    let test_dropped = dropped
                        .iter()
                        .any(|test| paired_with_budget(test, &plan.step));
                    if test_dropped && *kept && reads_a_report(plan.step.name) {
                        *kept = false;
                        notes.push(if plan.step.name == "test-budget" {
                            "note: --except test also excludes test-budget, which reads its report"
                                .to_owned()
                        } else {
                            format!(
                                "note: an excluded test step also excludes {}, which reads its report",
                                plan.step.name
                            )
                        });
                    }
                }
                keep
            }
            Self::From(name) => {
                let start = labels
                    .iter()
                    .position(|l| label_matches(l, name))
                    .ok_or_else(|| unknown_step(name, &plans))?;
                (0..labels.len()).map(|i| i >= start).collect()
            }
        };
        let budgets: Vec<Step> = plans
            .iter()
            .zip(&keep)
            .filter(|(p, k)| **k && reads_a_report(p.step.name))
            .map(|(p, _)| p.step.clone())
            .collect();
        for (plan, kept) in plans.iter().zip(keep.iter_mut()) {
            *kept |= budgets
                .iter()
                .any(|budget| paired_with_budget(&plan.step, budget));
        }
        let test_kept = plans.iter().zip(&keep).any(|(plan, kept)| {
            *kept && super::steps::is(plan.step.name, crate::config::Role::Tests)
        });
        if let Some((label, kept)) = labels.iter().zip(&mut keep).find(|(label, _)| {
            super::steps::name_of(crate::config::Role::CompanionTests)
                .is_some_and(|companion| label_matches(label, companion))
        }) {
            *kept = match self {
                Self::Except(names) => test_kept && !names.iter().any(|n| label_matches(label, n)),
                Self::Only(_) | Self::From(_) | Self::Every => *kept || test_kept,
            };
        }
        for (step, build) in builds {
            let wanted = plans
                .iter()
                .zip(&keep)
                .any(|(p, k)| *k && p.step.name == *step);
            for (plan, kept) in plans.iter().zip(keep.iter_mut()) {
                if wanted && !*kept && plan.step.name == *build {
                    *kept = true;
                    notes.push(format!(
                        "note: {step} also runs {build}, the build it reads"
                    ));
                }
            }
        }
        let partial = Partial {
            total: plans.len(),
            flags: if matches!(self, Self::Except(_)) {
                "--except"
            } else {
                "--only or --from"
            },
            notes,
        };
        let kept = plans
            .into_iter()
            .zip(keep)
            .filter_map(|(plan, kept)| kept.then_some(plan))
            .collect();
        Ok((kept, Some(partial)))
    }
}

/// Whether `name` reads the report of the test step right before it: a test budget or the
/// named-tests report.
fn reads_a_report(name: &str) -> bool {
    matches!(name, "test-budget" | "experiments-test-budget")
        || super::steps::is(name, crate::config::Role::NamedReport)
}

fn paired_with_budget(test: &Step, budget: &Step) -> bool {
    if super::steps::is(budget.name, crate::config::Role::NamedReport) {
        return super::steps::is(test.name, crate::config::Role::NamedTests);
    }
    match budget.name {
        "test-budget" => test.name == "test",
        "experiments-test-budget" => {
            test.name == "experiments-test" && test.target == budget.target
        }
        _ => false,
    }
}

/// Selects static steps before classifying them for execution, so no omitted step probes tools.
pub(super) fn rules(steps: Vec<Step>) -> Result<(Vec<Step>, Partial), String> {
    let partial = Partial {
        total: steps.len(),
        flags: "--rules",
        notes: Vec::new(),
    };
    let mut selected = Vec::new();
    for mut step in steps {
        match super::steps::require(step.name)?.rules {
            super::steps::Rules::Skip => continue,
            super::steps::Rules::Include => (),
            // These validators take no arguments. The full plan carries the Cargo command.
            super::steps::Rules::InProcess(_) => step.args.clear(),
        }
        selected.push(step);
    }
    Ok((selected, partial))
}

/// Whether the printed step `label` is one `name` selects: equal, or `name` then a space.
fn label_matches(label: &str, name: &str) -> bool {
    label
        .strip_prefix(name)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

/// The usage error for a step name that matches no planned step, listing the names that do.
fn unknown_step(name: &str, plans: &[Plan]) -> String {
    let mut valid: Vec<String> = Vec::new();
    for plan in plans {
        for candidate in [plan.step.name.to_owned(), step_label(&plan.step)] {
            if !valid.contains(&candidate) {
                valid.push(candidate);
            }
        }
    }
    format!(
        "unknown step `{name}`; steps in this plan: {}\n{USAGE}",
        valid.join(", ")
    )
}

/// The label a step prints in `step <label>: ...`: its name, then its target when it has one.
pub(super) fn step_label(step: &Step) -> String {
    step.target
        .as_ref()
        .map_or_else(|| step.name.to_owned(), |t| format!("{} {t}", step.name))
}
