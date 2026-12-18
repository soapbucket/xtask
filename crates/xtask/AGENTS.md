# xtask

The gate runner, merge train, doctor, workspace checks and release steps for a workspace described by its `.config/xtask.toml`.

## Ownership

- Owns `cargo xtask`: `check pr`, `check batch`, `check heavy`, `check base-red` and `check linux`, `precheck`, `doctor`, `merge`, `notices`, `command-table`, `bench-check` and the fuzz commands. Commands the manifest lists under `[forward]` run as `cargo run -p <package> -- <command>` (`src/e2e_forward.rs`).
- `src/config.rs` loads and checks the manifest. `src/check/steps.rs` builds the step catalog from its `[[step]]` entries, and the planners (`plan_pr.rs`, `plan_batch.rs`) expand it per tier. Code refers to a step by its role, never by its name.
- Reads every configuration file with the `toml` crate into typed structs or validated tables; a malformed file, an unknown closed-shape key or a wrong type names the file and the key.

## Invariants

- No workspace fact lives in code: crate names, paths, step names and environment names come from the manifest. `tests/it/no_workspace_names.rs` keeps the gated workspace's names out.
- Gate steps never loosen on their own: a skipped or weakened step is a reviewed manifest change.
- Plain `check pr` leaves the manifest's `deferred` steps to `check batch` on a diff with no `[durability]` path (#5840); `--train`, `--all` and every batch run them, and the batch runs the train plan's steps too (#5765).
- `#![forbid(unsafe_code)]` stays.
- `merge --train` drops a PR that changes the merge sources. `--owner-approved <pr>[,<pr>...]` keeps a named PR in the train, gated like any other; use it only when the PR carries a comment quoting the owner's approval.
- Remote `merge --train` gates set `BURST_MACHINE_EXIT=1`. Exit 77 retries the same checkout once on a fresh host; a second 77 holds the train with pending statuses and both logs. Exit 75 still parks a slot or runs the serial local gate.

## Fast Verification

```sh
cargo nextest run --locked -p xtask
cargo test --locked --doc -p xtask
```
