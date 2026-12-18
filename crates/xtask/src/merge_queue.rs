//! Pure speculative queue planning for #3326, slice B1.
//!
//! A start requests prefix preparation followed by gating. `Prepared` supplies the resulting
//! tree so the next slot can start before this gate finishes. Only the queue head can request
//! a pre-merge check; its success publication and merge form one ordered action batch.
//! Before the first merge, a base or rebuild mismatch restarts the queue up to
//! [`MAX_PRE_MERGE_REBUILDS`] times. The next mismatch or any mismatch after a merge stops it.
//! A check rebuilds the entry on the fetched tip with
//! merge-tree only (the host resets its gate worktree to that tip): even an equal base tree can
//! yield a different squash after the tip moves.
//!
//! State-by-event contract (each event must match the complete live gate id):
//!
//! | Event | Preparing | Running | Green | Checking | Merging |
//! | --- | --- | --- | --- | --- | --- |
//! | `Poll` | wait | wait | check if head | wait | wait |
//! | `Prepared` | save tree, run | ignore | ignore | ignore | ignore |
//! | `Finished(Green)` | stop: driver error | green, check if head | ignore | ignore | ignore |
//! | `Finished(Red)` | fail, remove | fail, remove | ignore | ignore | ignore |
//! | `Checked` | ignore | ignore | ignore | compare both trees; merge or restart/stop | ignore |
//! | `Dropped` | remove | remove | remove | remove | ignore |
//! | `MergeRefused` | ignore | ignore | ignore | ignore | revoke success, remove |
//! | `Merged` | ignore | ignore | ignore | ignore | verify tree, advance or stop |
//!
//! Removal cancels the removed attempt (except a completed red gate) and every started
//! descendant. Survivors restart on the nearest surviving predecessor's prepared tree, or
//! the last verified main tree when no predecessor remains. Drops never post failure.
//! After each event, available slots start and a green head requests a check. Stale ids and
//! duplicate/out-of-phase events are ignored except green before preparation, a driver error.
//! A stopped queue always holds; `Queue::is_drained` distinguishes normal completion from wait
//! or stop. A wrong post-merge tree stops descendants without canceling the squashed entry.
//!
//! B2 must update the pending status description to `spec:<tree12>,basetree:<tree12>` when it
//! supplies `Prepared`, using that tree and the base from `Start`/`Restart`. The earlier
//! `PostPending` revokes old success before preparation; its tree description is not yet known.

use std::{collections::VecDeque, num::NonZeroUsize};

/// An entry in the caller's ordered queue (normally a pull request number).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryId(pub u64);

/// Identifies one attempt; every event must echo the action's complete id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GateId {
    /// Queue entry being gated.
    pub entry: EntryId,
    /// Monotonically increasing attempt number within this planner.
    pub generation: u64,
}

/// Terminal outcome of a prepared gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// All required checks passed.
    Green,
    /// A required check failed; remove this entry from the prefix.
    Red,
}

/// Observations supplied by the driver; tree values are opaque identities.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event<T> {
    /// Ask for available work, including the initial gate starts.
    Poll,
    /// The driver constructed the tree including this entry on its requested base.
    Prepared {
        /// Attempt whose generation must match.
        gate: GateId,
        /// Prepared prefix tree including this entry.
        tree: T,
    },
    /// The gate completed, or preparation failed (`Red` needs no prepared tree).
    Finished {
        /// Attempt whose generation must match.
        gate: GateId,
        /// Result of all required checks.
        outcome: Outcome,
    },
    /// Freshly fetched main tree immediately before a proposed merge.
    Checked {
        /// Attempt whose generation must match.
        gate: GateId,
        /// Freshly fetched main tree.
        main_tree: T,
        /// Merge-tree rebuild of this entry on the freshly fetched tip.
        rebuilt_tree: T,
    },
    /// Remove an entry whose head changed, PR closed, or driver operation failed.
    /// Accepted before merging; this is not a failed gate verdict.
    Dropped {
        /// Attempt whose generation must match.
        gate: GateId,
    },
    /// The squash was refused and main was not changed by this attempt.
    MergeRefused {
        /// Attempt whose generation must match.
        gate: GateId,
    },
    /// Squash completed, followed by a fresh main-tree observation.
    Merged {
        /// Attempt whose generation must match.
        gate: GateId,
        /// Freshly fetched main tree.
        main_tree: T,
    },
}

/// Why the queue stopped without issuing further merges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// A pre-merge mismatch after [`MAX_PRE_MERGE_REBUILDS`] rebuilds, or any mismatch after a merge.
    TreeMismatch,
    /// Attempt ids cannot be reused, even if their counter is exhausted.
    GenerationExhausted,
    /// The driver reported green before supplying the prepared tree.
    UnpreparedGreen,
}

/// Effects for the driver to execute in order, never inside the planner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action<T> {
    /// Revoke any previous success before launching an attempt or after a refused merge.
    /// B2 updates the description on `Prepared` as specified in the module contract.
    PostPending {
        /// Attempt whose generation must match.
        gate: GateId,
    },
    /// Prepare and gate this entry on the specified prefix tree.
    Start {
        /// Attempt whose generation must match.
        gate: GateId,
        /// Exact predecessor tree assumed by this attempt.
        base_tree: T,
    },
    /// Prepare and gate a superseded entry on its replacement prefix.
    Restart {
        /// Attempt whose generation must match.
        gate: GateId,
        /// Exact predecessor tree assumed by this attempt.
        base_tree: T,
    },
    /// Cancel this attempt and discard later results; speculative statuses stay pending.
    Cancel {
        /// Attempt whose generation must match.
        gate: GateId,
    },
    /// Immediately report a red gate.
    PostFailure {
        /// Attempt whose generation must match.
        gate: GateId,
    },
    /// Fetch main and rebuild the head on that exact tip with merge-tree only; the host resets its
    /// gate worktree to that tip first.
    /// Return both the fetched main tree and rebuilt tree in `Checked`, even when the
    /// fetched tree equals `base_tree`: a moved commit can change the rebuild.
    /// Report a fetch/rebuild failure as `Dropped`.
    Check {
        /// Attempt whose generation must match.
        gate: GateId,
        /// Exact predecessor tree assumed by this attempt.
        base_tree: T,
    },
    /// Publish success for this exact gated tree, immediately followed by `Merge`.
    PostSuccess {
        /// Attempt whose generation must match.
        gate: GateId,
        /// Exact predecessor tree assumed by this attempt.
        base_tree: T,
        /// Prepared prefix tree including this entry.
        tree: T,
    },
    /// Squash this entry; respond with `Merged` after checking the resulting tree,
    /// or `MergeRefused` if the squash was refused without changing main.
    Merge {
        /// Attempt whose generation must match.
        gate: GateId,
    },
    /// No action until another observation arrives (also returned after draining).
    Hold,
    /// Terminal stop; subsequent observations cannot resume the queue.
    Stop {
        /// Terminal refusal reason.
        reason: StopReason,
    },
}

/// Maximum number of speculative prefixes that may run at once.
pub const MAX_DEPTH: usize = 3;

/// Maximum number of pre-merge rebuilds on a moved base or changed rebuild tree before stopping.
pub const MAX_PRE_MERGE_REBUILDS: usize = 3;

/// Invalid speculative queue configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueError {
    /// The requested depth exceeds [`MAX_DEPTH`].
    Depth(usize),
    /// A repeated entry would otherwise be merged twice.
    Duplicate(EntryId),
}

impl std::fmt::Display for QueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Depth(depth) => write!(f, "queue depth {depth} exceeds {MAX_DEPTH}"),
            Self::Duplicate(EntryId(entry)) => write!(f, "duplicate queue entry {entry}"),
        }
    }
}

impl std::error::Error for QueueError {}

/// A deterministic planner. The driver owns all tree construction and effects.
#[derive(Debug)]
pub struct Queue<T> {
    entries: VecDeque<Entry<T>>,
    base_tree: T,
    depth: NonZeroUsize,
    generation: u64,
    rebuilds: usize,
    merged_any: bool,
    stopped: bool,
}

#[derive(Debug)]
struct Entry<T> {
    id: EntryId,
    tried: bool,
    attempt: Option<Attempt<T>>,
}

#[derive(Debug)]
struct Attempt<T> {
    gate: GateId,
    base_tree: T,
    tree: Option<T>,
    phase: Phase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Preparing,
    Running,
    Green,
    Checking,
    Merging,
}

impl<T: Clone + Eq> Queue<T> {
    /// Builds an idle queue. Use depth one for serial execution, then send `Poll`.
    ///
    /// # Errors
    /// Returns an error if depth exceeds [`MAX_DEPTH`] or the ordered list contains a duplicate.
    pub fn new(entries: &[EntryId], base_tree: T, depth: NonZeroUsize) -> Result<Self, QueueError> {
        if depth.get() > MAX_DEPTH {
            return Err(QueueError::Depth(depth.get()));
        }
        let mut seen = std::collections::BTreeSet::new();
        for id in entries {
            if !seen.insert(id.0) {
                return Err(QueueError::Duplicate(*id));
            }
        }
        Ok(Self {
            entries: entries
                .iter()
                .map(|&id| Entry {
                    id,
                    tried: false,
                    attempt: None,
                })
                .collect(),
            base_tree,
            depth,
            generation: 0,
            rebuilds: 0,
            merged_any: false,
            stopped: false,
        })
    }

    /// Whether every entry was merged or removed without a terminal stop.
    pub fn is_drained(&self) -> bool {
        self.entries.is_empty() && !self.stopped
    }

    /// Number of pre-merge rebuilds performed after `Event::Checked` tree mismatches.
    #[must_use]
    pub fn rebuilds(&self) -> usize {
        self.rebuilds
    }

    /// Consumes one observation. Canceled, duplicate and out-of-phase events are ignored,
    /// except a green result before preparation, which stops with `UnpreparedGreen`.
    /// Execute each returned batch in order before delivering another event. In particular,
    /// `PostSuccess` and `Merge` must not be interleaved with another observation.
    pub fn advance(&mut self, event: Event<T>) -> Vec<Action<T>> {
        let mut actions = Vec::new();
        if !self.stopped {
            self.observe(event, &mut actions);
            if !self.stopped {
                self.drive(&mut actions);
            }
        }
        if actions.is_empty() {
            actions.push(Action::Hold);
        }
        actions
    }

    fn observe(&mut self, event: Event<T>, actions: &mut Vec<Action<T>>) {
        let gate = match &event {
            Event::Poll => return,
            Event::Prepared { gate, .. }
            | Event::Finished { gate, .. }
            | Event::Checked { gate, .. }
            | Event::Merged { gate, .. }
            | Event::Dropped { gate }
            | Event::MergeRefused { gate } => *gate,
        };
        let Some(position) = self
            .entries
            .iter()
            .position(|entry| entry.attempt.as_ref().is_some_and(|a| a.gate == gate))
        else {
            return;
        };
        let Some(attempt) = self
            .entries
            .get_mut(position)
            .and_then(|entry| entry.attempt.as_mut())
        else {
            return;
        };
        match event {
            Event::Prepared { tree, .. } if attempt.phase == Phase::Preparing => {
                attempt.tree = Some(tree);
                attempt.phase = Phase::Running;
            }
            Event::Finished {
                outcome: Outcome::Green,
                ..
            } if attempt.phase == Phase::Preparing => {
                self.stop(StopReason::UnpreparedGreen, actions);
            }
            Event::Dropped { .. } if attempt.phase != Phase::Merging => {
                self.cancel_from(position, actions);
                self.entries.remove(position);
            }
            Event::MergeRefused { .. } if attempt.phase == Phase::Merging => {
                actions.push(Action::PostPending { gate });
                self.cancel_from(position, actions);
                self.entries.remove(position);
            }
            Event::Finished { outcome, .. }
                if attempt.phase == Phase::Running
                    || (attempt.phase == Phase::Preparing && outcome == Outcome::Red) =>
            {
                if outcome == Outcome::Green {
                    attempt.phase = Phase::Green;
                } else {
                    actions.push(Action::PostFailure { gate });
                    self.entries.remove(position);
                    self.cancel_from(position, actions);
                }
            }
            Event::Checked {
                main_tree,
                rebuilt_tree,
                ..
            } if position == 0 && attempt.phase == Phase::Checking => {
                if main_tree == attempt.base_tree && attempt.tree.as_ref() == Some(&rebuilt_tree) {
                    if let Some(tree) = &attempt.tree {
                        attempt.phase = Phase::Merging;
                        actions.push(Action::PostSuccess {
                            gate,
                            base_tree: attempt.base_tree.clone(),
                            tree: tree.clone(),
                        });
                        actions.push(Action::Merge { gate });
                    }
                } else if self.merged_any || self.rebuilds >= MAX_PRE_MERGE_REBUILDS {
                    self.stop(StopReason::TreeMismatch, actions);
                } else {
                    self.cancel_from(0, actions);
                    self.base_tree = main_tree;
                    self.rebuilds += 1;
                }
            }
            Event::Merged { main_tree, .. } if position == 0 && attempt.phase == Phase::Merging => {
                let matches = attempt.tree.as_ref() == Some(&main_tree);
                // The squash already happened: only descendants can be canceled.
                self.entries.pop_front();
                if matches {
                    self.base_tree = main_tree;
                    self.merged_any = true;
                } else {
                    self.stop(StopReason::TreeMismatch, actions);
                }
            }
            Event::Poll
            | Event::Prepared { .. }
            | Event::Finished { .. }
            | Event::Checked { .. }
            | Event::Merged { .. }
            | Event::Dropped { .. }
            | Event::MergeRefused { .. } => {}
        }
    }

    fn cancel_from(&mut self, position: usize, actions: &mut Vec<Action<T>>) {
        for entry in self.entries.iter_mut().skip(position) {
            if let Some(attempt) = entry.attempt.take() {
                actions.push(Action::Cancel { gate: attempt.gate });
            }
        }
    }

    fn stop(&mut self, reason: StopReason, actions: &mut Vec<Action<T>>) {
        self.cancel_from(0, actions);
        self.stopped = true;
        actions.push(Action::Stop { reason });
    }

    fn drive(&mut self, actions: &mut Vec<Action<T>>) {
        let mut base_tree = self.base_tree.clone();
        for entry in self.entries.iter_mut().take(self.depth.get()) {
            if entry.attempt.is_none() {
                let Some(generation) = self.generation.checked_add(1) else {
                    self.stop(StopReason::GenerationExhausted, actions);
                    return;
                };
                self.generation = generation;
                let gate = GateId {
                    entry: entry.id,
                    generation,
                };
                actions.push(Action::PostPending { gate });
                actions.push(if entry.tried {
                    Action::Restart {
                        gate,
                        base_tree: base_tree.clone(),
                    }
                } else {
                    Action::Start {
                        gate,
                        base_tree: base_tree.clone(),
                    }
                });
                entry.tried = true;
                entry.attempt = Some(Attempt {
                    gate,
                    base_tree: base_tree.clone(),
                    tree: None,
                    phase: Phase::Preparing,
                });
            }
            let Some(tree) = entry.attempt.as_ref().and_then(|a| a.tree.as_ref()) else {
                break;
            };
            base_tree = tree.clone();
        }
        if let Some(attempt) = self
            .entries
            .front_mut()
            .and_then(|entry| entry.attempt.as_mut())
            && attempt.phase == Phase::Green
        {
            attempt.phase = Phase::Checking;
            actions.push(Action::Check {
                gate: attempt.gate,
                base_tree: attempt.base_tree.clone(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depth_above_three_is_refused() {
        for depth in [4, usize::MAX] {
            assert_eq!(
                Queue::new(&[EntryId(1)], "tip", NonZeroUsize::new(depth).unwrap()).unwrap_err(),
                QueueError::Depth(depth)
            );
        }
        assert_eq!(MAX_DEPTH, 3);
    }

    #[test]
    fn queue_errors_name_the_refused_value() {
        assert_eq!(QueueError::Depth(4).to_string(), "queue depth 4 exceeds 3");
        assert_eq!(
            QueueError::Duplicate(EntryId(7)).to_string(),
            "duplicate queue entry 7"
        );
    }

    type Actions = Vec<Action<&'static str>>;

    fn queue(depth: usize) -> Queue<&'static str> {
        Queue::new(
            &[EntryId(1), EntryId(2), EntryId(3)],
            "tip",
            NonZeroUsize::new(depth).unwrap(),
        )
        .unwrap()
    }

    fn gate(actions: &[Action<&str>], entry: u64) -> GateId {
        actions
            .iter()
            .find_map(|action| match action {
                Action::Start { gate, .. } | Action::Restart { gate, .. }
                    if gate.entry == EntryId(entry) =>
                {
                    Some(*gate)
                }
                Action::PostPending { .. }
                | Action::Start { .. }
                | Action::Restart { .. }
                | Action::Cancel { .. }
                | Action::PostFailure { .. }
                | Action::Check { .. }
                | Action::PostSuccess { .. }
                | Action::Merge { .. }
                | Action::Hold
                | Action::Stop { .. } => None,
            })
            .unwrap()
    }

    fn prepared(q: &mut Queue<&'static str>, gate: GateId, tree: &'static str) -> Actions {
        q.advance(Event::Prepared { gate, tree })
    }

    fn finished(q: &mut Queue<&'static str>, gate: GateId, outcome: Outcome) -> Actions {
        q.advance(Event::Finished { gate, outcome })
    }

    fn seeded() -> (Queue<&'static str>, [GateId; 3], Actions) {
        let mut q = queue(3);
        let mut actions = q.advance(Event::Poll);
        let g1 = gate(&actions, 1);
        let next = prepared(&mut q, g1, "t1");
        let g2 = gate(&next, 2);
        actions.extend(next);
        let next = prepared(&mut q, g2, "t2");
        let g3 = gate(&next, 3);
        actions.extend(next);
        actions.extend(prepared(&mut q, g3, "t3"));
        (q, [g1, g2, g3], actions)
    }

    fn merge(
        q: &mut Queue<&'static str>,
        gate: GateId,
        base_tree: &'static str,
        tree: &'static str,
    ) -> Actions {
        let mut actions = q.advance(Event::Checked {
            gate,
            main_tree: base_tree,
            rebuilt_tree: tree,
        });
        assert_eq!(
            actions,
            vec![
                Action::PostSuccess {
                    gate,
                    base_tree,
                    tree
                },
                Action::Merge { gate }
            ]
        );
        actions.extend(q.advance(Event::Merged {
            gate,
            main_tree: tree,
        }));
        actions
    }

    #[test]
    fn three_greens_start_and_merge_each_prefix_without_restart() {
        let (mut q, [g1, g2, g3], mut actions) = seeded();
        for (gate, base_tree) in [(g1, "tip"), (g2, "t1"), (g3, "t2")] {
            assert!(actions.contains(&Action::Start { gate, base_tree }));
        }
        assert_eq!(finished(&mut q, g3, Outcome::Green), vec![Action::Hold]);
        assert_eq!(finished(&mut q, g2, Outcome::Green), vec![Action::Hold]);
        assert_eq!(
            finished(&mut q, g1, Outcome::Green),
            vec![Action::Check {
                gate: g1,
                base_tree: "tip"
            }]
        );
        for (gate, base, tree) in [(g1, "tip", "t1"), (g2, "t1", "t2"), (g3, "t2", "t3")] {
            actions.extend(merge(&mut q, gate, base, tree));
        }
        assert_eq!(
            actions
                .iter()
                .filter(|a| matches!(a, Action::Start { .. }))
                .count(),
            3
        );
        assert_eq!(
            actions
                .iter()
                .filter_map(|a| match a {
                    Action::Merge { gate } => Some(*gate),
                    Action::PostPending { .. }
                    | Action::Start { .. }
                    | Action::Restart { .. }
                    | Action::Cancel { .. }
                    | Action::PostFailure { .. }
                    | Action::Check { .. }
                    | Action::PostSuccess { .. }
                    | Action::Hold
                    | Action::Stop { .. } => None,
                })
                .collect::<Vec<_>>(),
            vec![g1, g2, g3]
        );
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Restart { .. } | Action::Cancel { .. }))
        );
        assert_eq!(q.advance(Event::Poll), vec![Action::Hold]);
    }

    #[test]
    fn red_at_one_cancels_and_restarts_both_descendants() {
        let (mut q, [g1, g2, g3], _) = seeded();
        finished(&mut q, g2, Outcome::Green);
        finished(&mut q, g3, Outcome::Green);
        let actions = finished(&mut q, g1, Outcome::Red);
        let r2 = gate(&actions, 2);
        assert_eq!(
            actions,
            vec![
                Action::PostFailure { gate: g1 },
                Action::Cancel { gate: g2 },
                Action::Cancel { gate: g3 },
                Action::PostPending { gate: r2 },
                Action::Restart {
                    gate: r2,
                    base_tree: "tip"
                }
            ]
        );
        let actions = prepared(&mut q, r2, "r2");
        let r3 = gate(&actions, 3);
        assert_eq!(
            actions,
            vec![
                Action::PostPending { gate: r3 },
                Action::Restart {
                    gate: r3,
                    base_tree: "r2"
                }
            ]
        );
        prepared(&mut q, r3, "r3");
        assert_eq!(
            q.advance(Event::Checked {
                gate: r2,
                main_tree: "tip",
                rebuilt_tree: "r2",
            }),
            vec![Action::Hold]
        );
        assert_eq!(finished(&mut q, r3, Outcome::Green), vec![Action::Hold]);
        assert_eq!(
            finished(&mut q, r2, Outcome::Green),
            vec![Action::Check {
                gate: r2,
                base_tree: "tip"
            }]
        );
        merge(&mut q, r2, "tip", "r2");
        merge(&mut q, r3, "r2", "r3");
    }

    #[test]
    fn red_at_two_merges_one_and_restarts_three_on_tree_one() {
        let (mut q, [g1, g2, g3], _) = seeded();
        finished(&mut q, g3, Outcome::Green);
        let actions = finished(&mut q, g2, Outcome::Red);
        let r3 = gate(&actions, 3);
        assert_eq!(
            actions,
            vec![
                Action::PostFailure { gate: g2 },
                Action::Cancel { gate: g3 },
                Action::PostPending { gate: r3 },
                Action::Restart {
                    gate: r3,
                    base_tree: "t1"
                }
            ]
        );
        prepared(&mut q, r3, "t13");
        assert_eq!(finished(&mut q, r3, Outcome::Green), vec![Action::Hold]);
        finished(&mut q, g1, Outcome::Green);
        assert!(merge(&mut q, g1, "tip", "t1").contains(&Action::Check {
            gate: r3,
            base_tree: "t1"
        }));
        merge(&mut q, r3, "t1", "t13");
    }

    #[test]
    fn canceled_generation_results_and_preparations_are_ignored() {
        let (mut q, [g1, g2, g3], _) = seeded();
        let actions = finished(&mut q, g1, Outcome::Red);
        let r2 = gate(&actions, 2);
        assert_ne!(r2.generation, g2.generation);
        for event in [
            Event::Finished {
                gate: g2,
                outcome: Outcome::Green,
            },
            Event::Finished {
                gate: g3,
                outcome: Outcome::Red,
            },
            Event::Prepared {
                gate: g2,
                tree: "stale",
            },
            Event::Checked {
                gate: g2,
                main_tree: "tip",
                rebuilt_tree: "t2",
            },
            Event::Merged {
                gate: g2,
                main_tree: "t2",
            },
        ] {
            assert_eq!(q.advance(event), vec![Action::Hold]);
        }
        let actions = prepared(&mut q, r2, "r2");
        let r3 = gate(&actions, 3);
        assert!(actions.contains(&Action::Restart {
            gate: r3,
            base_tree: "r2"
        }));
    }

    fn prepare_suffix(
        q: &mut Queue<&'static str>,
        mut actions: Actions,
        entries: &[u64],
    ) -> Vec<GateId> {
        let mut gates = Vec::new();
        for &entry in entries {
            let next = gate(&actions, entry);
            let tree = ["t1", "t2", "t3"][usize::try_from(entry - 1).unwrap()];
            actions = prepared(q, next, tree);
            gates.push(next);
        }
        gates
    }

    fn expect_restart(actions: &[Action<&str>], old: &[GateId], base_tree: &str) {
        assert!(
            matches!(actions.last(), Some(Action::Restart { .. })),
            "expected restart on {base_tree}, got {actions:?}"
        );
        let head = gate(actions, old[0].entry.0);
        let mut expected: Vec<_> = old.iter().map(|&gate| Action::Cancel { gate }).collect();
        expected.extend([
            Action::PostPending { gate: head },
            Action::Restart {
                gate: head,
                base_tree,
            },
        ]);
        assert_eq!(actions, expected);
    }

    fn expect_tree_mismatch(actions: &[Action<&str>], old: &[GateId]) {
        let mut expected: Vec<_> = old.iter().map(|&gate| Action::Cancel { gate }).collect();
        expected.push(Action::Stop {
            reason: StopReason::TreeMismatch,
        });
        assert_eq!(actions, expected);
    }

    fn check(
        q: &mut Queue<&'static str>,
        gate: GateId,
        main_tree: &'static str,
        rebuilt_tree: &'static str,
    ) -> Actions {
        finished(q, gate, Outcome::Green);
        q.advance(Event::Checked {
            gate,
            main_tree,
            rebuilt_tree,
        })
    }

    #[test]
    fn mismatch_after_merge_stops_even_with_unused_rebuild_budget() {
        for prior in [0, 1] {
            let (mut q, first, _) = seeded();
            let (gates, base) = if prior == 0 {
                (first.to_vec(), "tip")
            } else {
                let actions = check(&mut q, first[0], "new", "t1");
                (prepare_suffix(&mut q, actions, &[1, 2, 3]), "new")
            };
            let [g1, g2, g3]: [GateId; 3] = gates.try_into().unwrap();
            finished(&mut q, g1, Outcome::Green);
            merge(&mut q, g1, base, "t1");
            let actions = check(&mut q, g2, "moved", "t2");
            expect_tree_mismatch(&actions, &[g2, g3]);
            assert_eq!(q.rebuilds(), prior);
            assert_eq!(
                q.advance(Event::Checked {
                    gate: g2,
                    main_tree: "t1",
                    rebuilt_tree: "t2",
                }),
                vec![Action::Hold]
            );
            assert_eq!(q.advance(Event::Poll), vec![Action::Hold]);
        }
    }

    #[test]
    fn three_pre_merge_mismatches_rebuild_and_merge_fourth_stops() {
        for stop in [false, true] {
            let (mut q, first, _) = seeded();
            let mut gates = first.to_vec();
            for (i, base) in ["new", "newer", "latest"].into_iter().enumerate() {
                let actions = check(&mut q, gates[0], base, "t1");
                expect_restart(&actions, &gates, base);
                assert_eq!(q.rebuilds(), i + 1);
                assert_eq!(
                    q.advance(Event::Checked {
                        gate: gates[0],
                        main_tree: "tip",
                        rebuilt_tree: "t1",
                    }),
                    vec![Action::Hold]
                );
                gates = prepare_suffix(&mut q, actions, &[1, 2, 3]);
            }
            if stop {
                let actions = check(&mut q, gates[0], "fourth", "t1");
                expect_tree_mismatch(&actions, &gates);
                assert!(!q.is_drained());
            } else {
                for (gate, (base, tree)) in
                    gates
                        .into_iter()
                        .zip([("latest", "t1"), ("t1", "t2"), ("t2", "t3")])
                {
                    finished(&mut q, gate, Outcome::Green);
                    merge(&mut q, gate, base, tree);
                }
                assert!(q.is_drained());
            }
            assert_eq!(q.rebuilds(), 3);
        }
    }

    #[test]
    fn rebuilds_count_survives_head_removal_and_stays_bounded() {
        let (mut q, first, _) = seeded();
        let mut gates = first.to_vec();
        for base in ["new", "newer"] {
            let actions = check(&mut q, gates[0], base, "t1");
            expect_restart(&actions, &gates, base);
            gates = prepare_suffix(&mut q, actions, &[1, 2, 3]);
        }
        let actions = finished(&mut q, gates[0], Outcome::Red);
        assert_eq!(q.rebuilds(), 2);
        gates = prepare_suffix(&mut q, actions, &[2, 3]);
        let actions = check(&mut q, gates[0], "latest", "t2");
        expect_restart(&actions, &gates, "latest");
        gates = prepare_suffix(&mut q, actions, &[2, 3]);
        let actions = check(&mut q, gates[0], "fourth", "t2");
        expect_tree_mismatch(&actions, &gates);
        assert_eq!(q.rebuilds(), 3);
    }

    #[test]
    fn speculative_success_waits_for_previous_merge_and_own_check() {
        let (mut q, [g1, g2, g3], actions) = seeded();
        for gate in [g1, g2, g3] {
            assert!(actions.contains(&Action::PostPending { gate }));
        }
        finished(&mut q, g1, Outcome::Green);
        for gate in [g2, g3] {
            assert_eq!(finished(&mut q, gate, Outcome::Green), vec![Action::Hold]);
            assert_eq!(
                q.advance(Event::Checked {
                    gate,
                    main_tree: "t1",
                    rebuilt_tree: "t2",
                }),
                vec![Action::Hold]
            );
        }
        assert_eq!(
            q.advance(Event::Checked {
                gate: g1,
                main_tree: "tip",
                rebuilt_tree: "t1",
            }),
            vec![
                Action::PostSuccess {
                    gate: g1,
                    base_tree: "tip",
                    tree: "t1"
                },
                Action::Merge { gate: g1 }
            ]
        );
        assert_eq!(
            q.advance(Event::Checked {
                gate: g2,
                main_tree: "t1",
                rebuilt_tree: "t2",
            }),
            vec![Action::Hold]
        );
        assert_eq!(
            q.advance(Event::Merged {
                gate: g1,
                main_tree: "t1"
            }),
            vec![Action::Check {
                gate: g2,
                base_tree: "t1"
            }]
        );
        merge(&mut q, g2, "t1", "t2");
    }

    #[test]
    fn depth_one_has_serial_action_order() {
        let mut q = queue(1);
        let mut actions = q.advance(Event::Poll);
        for (entry, base, tree) in [(1, "tip", "t1"), (2, "t1", "t2"), (3, "t2", "t3")] {
            let g = gate(&actions, entry);
            assert_eq!(
                actions,
                vec![
                    Action::PostPending { gate: g },
                    Action::Start {
                        gate: g,
                        base_tree: base
                    }
                ]
            );
            assert_eq!(prepared(&mut q, g, tree), vec![Action::Hold]);
            assert_eq!(
                finished(&mut q, g, Outcome::Green),
                vec![Action::Check {
                    gate: g,
                    base_tree: base
                }]
            );
            assert_eq!(
                q.advance(Event::Checked {
                    gate: g,
                    main_tree: base,
                    rebuilt_tree: tree,
                }),
                vec![
                    Action::PostSuccess {
                        gate: g,
                        base_tree: base,
                        tree
                    },
                    Action::Merge { gate: g }
                ]
            );
            assert_eq!(q.advance(Event::Poll), vec![Action::Hold]);
            actions = q.advance(Event::Merged {
                gate: g,
                main_tree: tree,
            });
        }
        assert_eq!(actions, vec![Action::Hold]);
        assert!(q.is_drained());
    }

    #[test]
    fn depth_two_counts_finished_but_unmerged_gates() {
        let mut q = queue(2);
        let g1 = gate(&q.advance(Event::Poll), 1);
        let g2 = gate(&prepared(&mut q, g1, "t1"), 2);
        assert_eq!(prepared(&mut q, g2, "t2"), vec![Action::Hold]);
        assert_eq!(finished(&mut q, g2, Outcome::Green), vec![Action::Hold]);
        finished(&mut q, g1, Outcome::Green);
        let actions = merge(&mut q, g1, "tip", "t1");
        let g3 = gate(&actions, 3);
        assert!(actions.contains(&Action::Start {
            gate: g3,
            base_tree: "t2"
        }));
    }

    #[test]
    fn duplicate_and_out_of_phase_events_cannot_change_a_gate() {
        let mut q = queue(1);
        let g1 = gate(&q.advance(Event::Poll), 1);
        prepared(&mut q, g1, "t1");
        assert_eq!(prepared(&mut q, g1, "forged"), vec![Action::Hold]);
        finished(&mut q, g1, Outcome::Green);
        assert_eq!(finished(&mut q, g1, Outcome::Red), vec![Action::Hold]);
        assert_eq!(
            q.advance(Event::Merged {
                gate: g1,
                main_tree: "t1"
            }),
            vec![Action::Hold]
        );
        q.advance(Event::Checked {
            gate: g1,
            main_tree: "tip",
            rebuilt_tree: "t1",
        });
        assert_eq!(
            q.advance(Event::Checked {
                gate: g1,
                main_tree: "moved",
                rebuilt_tree: "t1",
            }),
            vec![Action::Hold]
        );
        let actions = q.advance(Event::Merged {
            gate: g1,
            main_tree: "t1",
        });
        assert!(actions.contains(&Action::Start {
            gate: gate(&actions, 2),
            base_tree: "t1"
        }));
        assert_eq!(
            q.advance(Event::Merged {
                gate: g1,
                main_tree: "t1"
            }),
            vec![Action::Hold]
        );
    }

    #[test]
    fn wrong_post_merge_tree_stops_before_any_later_success() {
        let (mut q, [g1, g2, g3], _) = seeded();
        for gate in [g1, g2, g3] {
            finished(&mut q, gate, Outcome::Green);
        }
        q.advance(Event::Checked {
            gate: g1,
            main_tree: "tip",
            rebuilt_tree: "t1",
        });
        assert_eq!(
            q.advance(Event::Merged {
                gate: g1,
                main_tree: "wrong"
            }),
            vec![
                Action::Cancel { gate: g2 },
                Action::Cancel { gate: g3 },
                Action::Stop {
                    reason: StopReason::TreeMismatch
                }
            ]
        );
    }

    #[test]
    fn rebuilt_green_can_merge_only_on_its_new_base_and_tree() {
        let mut q = queue(1);
        let g1 = gate(&q.advance(Event::Poll), 1);
        prepared(&mut q, g1, "t1");
        finished(&mut q, g1, Outcome::Green);
        let r1 = gate(
            &q.advance(Event::Checked {
                gate: g1,
                main_tree: "new",
                rebuilt_tree: "t1",
            }),
            1,
        );
        prepared(&mut q, r1, "n1");
        assert_eq!(finished(&mut q, g1, Outcome::Green), vec![Action::Hold]);
        assert_eq!(
            finished(&mut q, r1, Outcome::Green),
            vec![Action::Check {
                gate: r1,
                base_tree: "new"
            }]
        );
        merge(&mut q, r1, "new", "n1");
    }

    #[test]
    fn empty_queue_is_drained_and_duplicate_entries_are_refused() {
        let depth = NonZeroUsize::new(MAX_DEPTH).unwrap();
        let mut q = Queue::new(&[], "tip", depth).unwrap();
        assert!(q.is_drained());
        assert_eq!(q.advance(Event::Poll), vec![Action::Hold]);
        assert_eq!(
            Queue::new(&[EntryId(1), EntryId(1)], "tip", depth).unwrap_err(),
            QueueError::Duplicate(EntryId(1))
        );
    }

    #[test]
    fn generation_exhaustion_cancels_live_gates_and_stops() {
        let mut q = queue(3);
        q.generation = u64::MAX - 1;
        let g1 = gate(&q.advance(Event::Poll), 1);
        assert_eq!(g1.generation, u64::MAX);
        assert_eq!(
            prepared(&mut q, g1, "t1"),
            vec![
                Action::Cancel { gate: g1 },
                Action::Stop {
                    reason: StopReason::GenerationExhausted
                }
            ]
        );
        assert_eq!(q.advance(Event::Poll), vec![Action::Hold]);
    }

    #[test]
    fn preparation_failure_rejects_entry_without_waiting_for_a_tree() {
        let mut q = queue(3);
        let g1 = gate(&q.advance(Event::Poll), 1);
        let actions = finished(&mut q, g1, Outcome::Red);
        let g2 = gate(&actions, 2);
        assert_eq!(
            actions,
            vec![
                Action::PostFailure { gate: g1 },
                Action::PostPending { gate: g2 },
                Action::Start {
                    gate: g2,
                    base_tree: "tip"
                }
            ]
        );
    }

    #[test]
    fn equal_base_tree_with_changed_rebuild_never_merges() {
        let (mut q, first, _) = seeded();
        let mut gates = first.to_vec();
        for rebuilds in 1..=3 {
            let actions = check(&mut q, gates[0], "tip", "changed");
            expect_restart(&actions, &gates, "tip");
            assert_eq!(q.rebuilds(), rebuilds);
            gates = prepare_suffix(&mut q, actions, &[1, 2, 3]);
        }
        let actions = check(&mut q, gates[0], "tip", "changed");
        expect_tree_mismatch(&actions, &gates);
        assert_eq!(q.rebuilds(), 3);

        let (mut q, [g1, g2, g3], _) = seeded();
        finished(&mut q, g1, Outcome::Green);
        merge(&mut q, g1, "tip", "t1");
        let actions = check(&mut q, g2, "t1", "changed");
        expect_tree_mismatch(&actions, &[g2, g3]);
        assert_eq!(q.rebuilds(), 0);
    }

    #[test]
    fn refused_merge_drops_head_revokes_success_and_restarts_suffix() {
        let (mut q, [g1, g2, g3], _) = seeded();
        for g in [g1, g2, g3] {
            finished(&mut q, g, Outcome::Green);
        }
        // A refusal after an earlier merge must preserve the last merged tree.
        merge(&mut q, g1, "tip", "t1");
        assert_eq!(
            q.advance(Event::Checked {
                gate: g2,
                main_tree: "t1",
                rebuilt_tree: "t2",
            }),
            vec![
                Action::PostSuccess {
                    gate: g2,
                    base_tree: "t1",
                    tree: "t2"
                },
                Action::Merge { gate: g2 },
            ]
        );
        assert_eq!(q.advance(Event::Dropped { gate: g2 }), vec![Action::Hold]);
        let actions = q.advance(Event::MergeRefused { gate: g2 });
        let r3 = gate(&actions, 3);
        assert_eq!(
            actions,
            vec![
                Action::PostPending { gate: g2 },
                Action::Cancel { gate: g2 },
                Action::Cancel { gate: g3 },
                Action::PostPending { gate: r3 },
                Action::Restart {
                    gate: r3,
                    base_tree: "t1"
                },
            ]
        );
        for event in [
            Event::MergeRefused { gate: g2 },
            Event::Merged {
                gate: g2,
                main_tree: "t2",
            },
        ] {
            assert_eq!(q.advance(event), vec![Action::Hold]);
        }
        prepared(&mut q, r3, "t13");
        finished(&mut q, r3, Outcome::Green);
        merge(&mut q, r3, "t1", "t13");
        assert!(q.is_drained());
    }

    #[test]
    fn dropped_green_entry_cancels_suffix_and_restarts_on_last_good_tree() {
        let (mut q, [g1, g2, g3], _) = seeded();
        finished(&mut q, g2, Outcome::Green);
        finished(&mut q, g3, Outcome::Green);
        let actions = q.advance(Event::Dropped { gate: g2 });
        let r3 = gate(&actions, 3);
        assert_eq!(
            actions,
            vec![
                Action::Cancel { gate: g2 },
                Action::Cancel { gate: g3 },
                Action::PostPending { gate: r3 },
                Action::Restart {
                    gate: r3,
                    base_tree: "t1"
                },
            ]
        );
        assert_eq!(q.advance(Event::Dropped { gate: g2 }), vec![Action::Hold]);
        assert_eq!(finished(&mut q, g2, Outcome::Red), vec![Action::Hold]);
        finished(&mut q, g1, Outcome::Green);
        merge(&mut q, g1, "tip", "t1");
        prepared(&mut q, r3, "t13");
        finished(&mut q, r3, Outcome::Green);
        merge(&mut q, r3, "t1", "t13");
        assert!(q.is_drained());
    }

    #[test]
    fn dropped_head_is_accepted_in_preparing_running_and_checking() {
        for phase in [Phase::Preparing, Phase::Running, Phase::Checking] {
            let mut q = queue(1);
            let g1 = gate(&q.advance(Event::Poll), 1);
            if phase != Phase::Preparing {
                prepared(&mut q, g1, "t1");
            }
            if phase == Phase::Checking {
                finished(&mut q, g1, Outcome::Green);
            }
            assert_eq!(
                q.advance(Event::MergeRefused { gate: g1 }),
                vec![Action::Hold]
            );
            let actions = q.advance(Event::Dropped { gate: g1 });
            let g2 = gate(&actions, 2);
            assert_eq!(
                actions,
                vec![
                    Action::Cancel { gate: g1 },
                    Action::PostPending { gate: g2 },
                    Action::Start {
                        gate: g2,
                        base_tree: "tip"
                    },
                ]
            );
            assert!(!q.is_drained());
        }
    }

    #[test]
    fn green_before_prepared_stops_as_driver_error() {
        let mut q = queue(1);
        let g1 = gate(&q.advance(Event::Poll), 1);
        assert_eq!(
            finished(&mut q, g1, Outcome::Green),
            vec![
                Action::Cancel { gate: g1 },
                Action::Stop {
                    reason: StopReason::UnpreparedGreen
                },
            ]
        );
        assert!(!q.is_drained());
        assert_eq!(prepared(&mut q, g1, "late"), vec![Action::Hold]);
    }

    // Adapted from the round-one reviewer oracle: observations and emitted effects only.

    #[test]
    fn oracle_random_walk() {
        use std::collections::BTreeMap;
        #[derive(Default, Clone)]
        struct ObservedGate {
            base: u64,
            tree: Option<u64>,
            green: bool,
            dead: bool,
            checking: bool,
            merging: bool,
            merged: bool,
        }
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut rnd = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut merges_seen = 0_u64;
        let mut stops_seen = 0_u64;
        let mut restarts_seen = 0_u64;
        let mut multi_rebuild_walks = 0_u64;
        let mut drained = 0_u64;
        let mut drops_seen = 0_u64;
        let mut refusals_seen = 0_u64;
        for walk in 0..20_000_u64 {
            let depth = 1 + usize::try_from(walk % 3).unwrap();
            let ids = [EntryId(1), EntryId(2), EntryId(3)];
            let mut q = Queue::new(&ids, 1000_u64, NonZeroUsize::new(depth).unwrap()).unwrap();
            let mut gates: Vec<GateId> = vec![];
            let mut info: BTreeMap<u64, ObservedGate> = BTreeMap::new();
            let mut stopped = false;
            let mut done: Vec<u64> = vec![];
            let mut last_merged: Option<u64> = None;
            let mut rebuilds = 0;
            let mut trace = vec![];
            let mut main = 1000;
            let honest = walk % 2 == 0;
            for _ in 0..60 {
                let ev: Event<u64> = if gates.is_empty() || rnd(10) == 0 {
                    Event::Poll
                } else {
                    let n = u64::try_from(gates.len()).unwrap();
                    let idx = if rnd(4) == 0 {
                        rnd(n)
                    } else {
                        n - 1 - rnd(n.min(3))
                    };
                    let mut g = *gates
                        .get(usize::try_from(idx).unwrap())
                        .expect("index below gate count");
                    let gi = info.get(&g.generation).expect("issued generation").clone();
                    if !honest && rnd(20) == 0 {
                        // Stale generation and forged entry ids must be ignored.
                        if rnd(2) == 0 {
                            g.generation += 1000;
                        } else {
                            g.entry = EntryId(99);
                        }
                    }
                    let bad = |r: u64| !honest && r == 0;
                    match rnd(12) {
                        0 | 1 => Event::Prepared {
                            gate: g,
                            tree: if bad(rnd(6)) {
                                rnd(50)
                            } else {
                                gi.base * 10 + g.entry.0
                            },
                        },
                        2 | 3 if honest && gi.tree.is_none() => Event::Prepared {
                            gate: g,
                            tree: gi.base * 10 + g.entry.0,
                        },
                        2 | 3 => Event::Finished {
                            gate: g,
                            outcome: Outcome::Green,
                        },
                        4 => Event::Finished {
                            gate: g,
                            outcome: if honest && gi.tree.is_some() && rnd(3) != 0 {
                                Outcome::Green
                            } else {
                                Outcome::Red
                            },
                        },
                        5 | 6 => Event::Checked {
                            gate: g,
                            main_tree: if rnd(6) == 0 { 5000 + rnd(3) } else { gi.base },
                            rebuilt_tree: if rnd(6) == 0 { 9 } else { gi.tree.unwrap_or(8) },
                        },
                        7 | 8 => Event::Merged {
                            gate: g,
                            main_tree: if bad(rnd(5)) { 7 } else { gi.tree.unwrap_or(8) },
                        },
                        9 | 10 => Event::Dropped { gate: g },
                        _ => Event::MergeRefused { gate: g },
                    }
                };
                let mut removed = None;
                let mut refused = false;
                let mut expected_stop = None;
                let mut expected_rebuild = false;
                let event_gate = match &ev {
                    Event::Poll => None,
                    Event::Prepared { gate, .. }
                    | Event::Finished { gate, .. }
                    | Event::Checked { gate, .. }
                    | Event::Merged { gate, .. }
                    | Event::Dropped { gate }
                    | Event::MergeRefused { gate } => Some(*gate),
                };
                let live = !stopped
                    && event_gate.is_some_and(|g| {
                        gates.contains(&g)
                            && info
                                .get(&g.generation)
                                .is_some_and(|e| !e.dead && !e.merged)
                    });
                if live {
                    match &ev {
                        Event::Prepared { gate, tree } => {
                            let e = info.get_mut(&gate.generation).unwrap();
                            if !e.dead && e.tree.is_none() {
                                e.tree = Some(*tree);
                            }
                        }
                        Event::Finished { gate, outcome } => {
                            let e = info.get_mut(&gate.generation).unwrap();
                            if !e.dead && !e.green {
                                if *outcome == Outcome::Green {
                                    if e.tree.is_some() {
                                        e.green = true;
                                    } else {
                                        expected_stop = Some(StopReason::UnpreparedGreen);
                                    }
                                } else {
                                    e.dead = true;
                                }
                            }
                        }
                        Event::Merged { gate, main_tree } => {
                            let e = info.get_mut(&gate.generation).unwrap();
                            if e.merging {
                                e.merged = true;
                                done.push(gate.entry.0);
                                if e.tree == Some(*main_tree) {
                                    last_merged = Some(*main_tree);
                                    main = *main_tree;
                                    merges_seen += 1;
                                } else {
                                    expected_stop = Some(StopReason::TreeMismatch);
                                }
                            }
                        }
                        Event::Dropped { gate } | Event::MergeRefused { gate } => {
                            let e = info.get(&gate.generation).expect("issued generation");
                            refused = matches!(ev, Event::MergeRefused { .. });
                            if e.merging == refused {
                                removed = Some(*gate);
                                done.push(gate.entry.0);
                                if refused {
                                    refusals_seen += 1;
                                } else {
                                    drops_seen += 1;
                                }
                            }
                        }
                        Event::Checked {
                            gate,
                            main_tree,
                            rebuilt_tree,
                        } => {
                            let e = info.get(&gate.generation).expect("issued generation");
                            if e.checking
                                && !e.merging
                                && (e.base != *main_tree || e.tree != Some(*rebuilt_tree))
                            {
                                if rebuilds >= MAX_PRE_MERGE_REBUILDS || last_merged.is_some() {
                                    expected_stop = Some(StopReason::TreeMismatch);
                                } else {
                                    expected_rebuild = true;
                                    main = *main_tree;
                                }
                            }
                        }
                        Event::Poll => {}
                    }
                }
                let actions = q.advance(ev.clone());
                trace.push((ev.clone(), actions.clone()));
                let ctx = || format!("walk {walk} depth {depth}\n{trace:#?}");
                if let Some(reason) = expected_stop {
                    assert_eq!(actions.last(), Some(&Action::Stop { reason }), "{}", ctx());
                }
                if let Some(gate) = removed {
                    let mut expected: Vec<_> = gates
                        .iter()
                        .filter(|g| {
                            g.entry.0 >= gate.entry.0
                                && info
                                    .get(&g.generation)
                                    .is_some_and(|e| !e.dead && !e.merged)
                        })
                        .map(|g| Action::Cancel { gate: *g })
                        .collect();
                    if refused {
                        expected.insert(0, Action::PostPending { gate });
                    }
                    assert!(actions.starts_with(&expected), "removal {}", ctx());
                    assert!(
                        !actions
                            .iter()
                            .any(|a| matches!(a, Action::PostFailure { .. })),
                        "{}",
                        ctx()
                    );
                }
                if stopped {
                    assert_eq!(actions, vec![Action::Hold], "{}", ctx());
                }
                let earlier_done = |done: &[u64], k: u64| (1..k).all(|j| done.contains(&j));
                let mut cancels = 0;
                for (i, a) in actions.iter().enumerate() {
                    match a {
                        Action::Hold => assert_eq!(actions.len(), 1, "{}", ctx()),
                        Action::PostPending { gate } => {
                            if refused && removed == Some(*gate) {
                                assert_eq!(i, 0, "{}", ctx());
                                continue;
                            }
                            assert!(
                                matches!(actions.get(i + 1), Some(Action::Start { gate: g, .. } | Action::Restart { gate: g, .. }) if g == gate),
                                "{}",
                                ctx()
                            );
                        }
                        Action::Start { gate, base_tree } | Action::Restart { gate, base_tree } => {
                            assert!(
                                matches!(actions.get(i.wrapping_sub(1)), Some(Action::PostPending { gate: g }) if g == gate),
                                "{}",
                                ctx()
                            );
                            assert!(!info.contains_key(&gate.generation), "{}", ctx());
                            assert!(!done.contains(&gate.entry.0), "{}", ctx());
                            for g in &gates {
                                let e = info.get(&g.generation).expect("issued generation");
                                assert!(
                                    g.entry != gate.entry || e.dead || e.merged,
                                    "two live {}",
                                    ctx()
                                );
                            }
                            // chain: base is the prepared tree of the nearest earlier not-done entry, else last main
                            let prev = (1..gate.entry.0).rev().find(|j| !done.contains(j));
                            if let Some(p) = prev {
                                let live = gates
                                    .iter()
                                    .rev()
                                    .find(|g| {
                                        g.entry.0 == p
                                            && !info
                                                .get(&g.generation)
                                                .expect("issued generation")
                                                .dead
                                    })
                                    .map(|g| {
                                        info.get(&g.generation).expect("issued generation").tree
                                    });
                                assert_eq!(live, Some(Some(*base_tree)), "chain {}", ctx());
                            } else {
                                assert_eq!(*base_tree, main, "main {}", ctx());
                            }
                            info.insert(
                                gate.generation,
                                ObservedGate {
                                    base: *base_tree,
                                    ..ObservedGate::default()
                                },
                            );
                            gates.push(*gate);
                        }
                        Action::Cancel { gate } => {
                            cancels += 1;
                            let e = info.get_mut(&gate.generation).unwrap();
                            assert!(!e.merged, "cancel after squash {}", ctx());
                            e.dead = true;
                        }
                        Action::PostFailure { gate } => {
                            assert!(
                                matches!(&ev, Event::Finished { gate: g, outcome: Outcome::Red } if g == gate),
                                "{}",
                                ctx()
                            );
                            assert!(!done.contains(&gate.entry.0), "{}", ctx());
                            done.push(gate.entry.0);
                        }
                        Action::Check { gate, base_tree } => {
                            let e = info.get(&gate.generation).expect("issued generation");
                            assert!(
                                e.green && !e.dead && !e.merging && e.base == *base_tree,
                                "{}",
                                ctx()
                            );
                            assert!(earlier_done(&done, gate.entry.0), "{}", ctx());
                            info.get_mut(&gate.generation).unwrap().checking = true;
                        }
                        Action::PostSuccess {
                            gate,
                            base_tree,
                            tree,
                        } => {
                            assert!(
                                matches!(actions.get(i + 1), Some(Action::Merge { gate: g }) if g == gate),
                                "{}",
                                ctx()
                            );
                            assert!(
                                matches!(&ev, Event::Checked { gate: g, main_tree, rebuilt_tree } if g == gate && main_tree == base_tree && rebuilt_tree == tree),
                                "{}",
                                ctx()
                            );
                            let e = info.get_mut(&gate.generation).unwrap();
                            assert!(
                                e.green
                                    && e.checking
                                    && !e.dead
                                    && !e.merging
                                    && e.base == *base_tree
                                    && e.tree == Some(*tree),
                                "{}",
                                ctx()
                            );
                            e.merging = true;
                            assert!(earlier_done(&done, gate.entry.0), "{}", ctx());
                            assert!(!done.contains(&gate.entry.0), "{}", ctx());
                            if let Some(t) = last_merged {
                                assert_eq!(t, *base_tree, "{}", ctx());
                            }
                            for g in &gates {
                                let o = info.get(&g.generation).expect("issued generation");
                                assert!(
                                    g == gate || !o.merging || o.merged || o.dead,
                                    "two merging {}",
                                    ctx()
                                );
                            }
                        }
                        Action::Merge { gate } => {
                            assert!(
                                matches!(actions.get(i.wrapping_sub(1)), Some(Action::PostSuccess { gate: g, .. }) if g == gate),
                                "{}",
                                ctx()
                            );
                        }
                        Action::Stop { .. } => {
                            assert_eq!(i, actions.len() - 1, "{}", ctx());
                            stopped = true;
                            stops_seen += 1;
                        }
                    }
                }
                if let Event::Checked { .. } = &ev {
                    assert_eq!(cancels > 0 && !stopped, expected_rebuild, "{}", ctx());
                    if cancels > 0 && !stopped {
                        rebuilds += 1;
                        restarts_seen += 1;
                        assert!(last_merged.is_none(), "restart after merge {}", ctx());
                    }
                }
                assert!(rebuilds <= MAX_PRE_MERGE_REBUILDS, "{}", ctx());
                assert_eq!(q.rebuilds(), rebuilds, "{}", ctx());
                let live = gates
                    .iter()
                    .filter(|g| {
                        let e = info.get(&g.generation).expect("issued generation");
                        !e.dead && !e.merged
                    })
                    .count();
                assert!(live <= depth, "{}", ctx());
                if stopped {
                    assert_eq!(live, 0, "{}", ctx());
                }
                assert_eq!(q.is_drained(), done.len() == 3 && !stopped, "{}", ctx());
            }
            multi_rebuild_walks += u64::from(rebuilds > 1);
            if q.is_drained() {
                drained += 1;
            }
        }
        eprintln!(
            "merges {merges_seen} stops {stops_seen} restarts {restarts_seen} drained {drained} drops {drops_seen} refusals {refusals_seen}"
        );
        assert!(
            merges_seen > 1000
                && stops_seen > 1000
                && restarts_seen > 100
                && multi_rebuild_walks > 0
                && drained > 100
                && drops_seen > 1000
                && refusals_seen > 100
        );
    }
}
