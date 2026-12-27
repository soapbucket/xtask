# Commands

Every command `cargo xtask` runs, its flags, its exit codes and the environment it reads. The dispatch is in `crates/xtask/src/main.rs`; the one-line list is `COMMANDS` in `crates/xtask/src/command_table.rs`, which a unit test keeps in step with the dispatch.

Run any command from inside the workspace. xtask walks up to the nearest `rust-toolchain.toml` and loads `.config/xtask.toml` there ([manifest.md](manifest.md)). `help`, `host-drift` and `worktree` do not need the manifest.

## Exit codes

Unless a command says otherwise:

| Code | Meaning |
| --- | --- |
| 0 | Passed. |
| 1 | A check failed: a red step, a stale page, a failed doctor line. |
| 2 | Usage or setup error. The message goes to stderr as `xtask: <message>`. A child process killed by a signal also reports 2. |

## Help

```sh
cargo xtask --help        # also -h and help
```

Prints every command with its usage line and summary, then the manifest's forwarded commands. Outside a workspace it prints xtask's own commands only. An unknown command fails with exit 2 and lists the command names.

## Gates

### `check pr`

```text
cargo xtask check pr [--base <rev>] [--no-test-cache] [--all] [--train] [--no-fail-fast] [--base-red]
                     [--plan-only] [--tests touched|scope] [--test-name <crate::path::test>]...
                     [--only <step>[,<step>...] | --except <step>[,<step>...] | --from <step> | --rules]
```

The PR gate. It diffs `HEAD` from the merge base with `--base` (default `repo.main`), picks the scope and tier, plans the manifest's `pr` steps and runs them. On a diff with no `[durability]` path, plain `check pr` leaves the manifest's `deferred` steps to `check batch`. [gates.md](gates.md) explains the planning.

| Flag | Effect |
| --- | --- |
| `--base <rev>` | Diff from this revision instead of `repo.main`. |
| `--no-test-cache` | Do not use the test cache. |
| `--all` | Gate the whole workspace as if every path changed: scope `all`, tier `full`, every `with_all` step planned, train-tier tests included, `base-red` left out. |
| `--train` | The merge train's gate: nextest gets `--retries 1`, and train-only crates in scope are tested in full. With `--base`, `base-red` is left out. The test cache is off. |
| `--no-fail-fast` | Passes `--no-fail-fast` to nextest. |
| `--base-red` | Plans the `base-red` step when a `.rs` file changed. Ignored with `--all`, and with `--train --base`. |
| `--only <steps>` | Runs only the named steps. Comma-separated; the flag may repeat. |
| `--except <steps>` | Runs every planned step but the named ones. Comma-separated; the flag may repeat. |
| `--from <step>` | Runs the first matching step and every step after it in plan order. |
| `--rules` | Runs only the steps whose `tier` includes `rules`: no compile and no test. Cannot be combined with `--only`, `--except`, `--from` or `--base-red`. |
| `--tests touched` | Narrows the test step to the modules the diff touches, plus the integration modules that reference them, with `--no-tests warn`. A path it cannot map keeps the full step and says why. Ignored with `--train` and `--all`. `--tests scope` is the default. The test cache is off. |
| `--test-name <test>` | Adds the `named-tests` and `named-report` steps for `crate::path::test`. The flag may repeat. The test cache is off. |
| `--plan-only` | Prints the plan as JSON lines and runs nothing. See below. |

With `--plan-only`, each line is an object with `label`, `tier` (`pr:light`, `pr:full`, `rules` or `batch`), `lane`, `status` (`run`, `held`, `skipped`, `missing` or `deferred`), `command` and `note`, in that order. The steps a plain `check pr` defers come after the plan as `deferred` lines with the note `deferred to batch`; an `--only` or `--from` run lists none, and `--except` leaves out the ones it names. `check batch --plan-only` prints the batch plan the same way, the train plan it holds included.

After the JSON lines, `check pr --plan-only` prints one `pr-step: <state> <label>` line per planned step (`run`, `skip`, `held` or `missing`), then one `pr-identity: <json>` record per step with the command it would run. `check batch --plan-only` prints the full plan's `batch-step:` and `batch-identity:` lines, before `--only`, `--except` or `--from` select from it, as a batch run prints them before its first step. A workspace's shadow check compares these lines between two tools.

A step name matches a step whose printed label (`<name>` or `<name> <target>`) equals it, and every step whose label starts with `<name> `. So `build-compile` selects every per-crate `build-compile` step and `build-compile alpha` selects one. An `--only` or `--from` name that matches nothing is a usage error that lists the plan's step names; an `--except` name that matches nothing only adds a note.

A selected run, and a `--rules` run, end with `check-result: selected=<n> ok=<n> ...` and a `partial:` line, so a reader of the result line never takes it for a full gate.

Output: `scope: <crates|all|none>`, `tier: light|full (<reason>)`, optional `train pr tests:` lines, a `deferred to batch: <label>` line per deferred step, a `tests: scope` or `tests: touched (...)` line (and `tests skipped:` with `--tests touched`), one `step <label>: <result>` line per step, and `check-result: ok=<n> failed=<n> not_run=<n> held=<n>` last (`warn=<n>` is added when a step warned). A step result is `ok (<s>s)`, `FAIL ...`, `ERROR <message>`, `not run (<reason>; <s>s)`, `warn (...)`, `skipped: <reason>` or `held (scope none)`.

Exit 0 when nothing failed, 1 otherwise, 2 on a usage or setup error.

### `check base-red`

```text
cargo xtask check base-red [--base <rev>]
```

Runs the tests the branch adds or changes on its merge base, with only its test code applied, then reruns them on the head, and reports each test's base and head result in `target/base-red/report.md`. It is report only. The same work runs as the `base-red` step of `check pr --base-red`. Its deadline is the `base-red` class (`XTASK_BASE_RED_DEADLINE_SECS`, 900 s). Past it the step stops its cargo, removes the base tree and still ends ok.

### `check batch`

```text
cargo xtask check batch [--base <rev>] [--no-test-cache] [--plan-only] [--<on-demand flag>...]
                        [--only <step>[,<step>...] | --except <step>[,<step>...] | --from <step> [--resume <log>]]
                        [--hosts <2|3> [--times <log>]] [--shard <k>/<n>]
```

The batch gate: the manifest's `batch` steps on the whole workspace, at `HEAD`, diffed from the batch base. It refuses a working tree with changes outside `target/`, a host under `repo.batch_memory_gib`, and a second run while one holds `target/xtask/batch-state.lock`. [gates.md](gates.md#check-batch) explains the state file and the `batch-green:` record.

| Flag | Effect |
| --- | --- |
| `--base <rev>` | Diff from this revision. Without it the base comes from `repo.batch_base_cmd`, then from `target/xtask/last-batch`. |
| `--no-test-cache` | Do not use the test cache. |
| `--plan-only` | Prints the plan as JSON lines, as in `check pr`, and runs nothing. It needs no clean tree, memory floor or state lock. Cannot be combined with `--hosts`, `--shard` or `--resume`. |
| `--<word>` | Plans every step whose `demand` is `<word>`. Without the flag those steps show `skipped: on demand (--<word>)`. |
| `--only`, `--except`, `--from` | As in `check pr`. A selected run adds results to the state of the same head, base and plan. `--only` and `--except` start any other state over; `--from` refuses it. A step that reads a release build keeps that build step, with a note. |
| `--resume <log>` | With `--from` only: seeds the state from an earlier run's log. |
| `--hosts <2\|3>` | Splits the batch across 2 or 3 burst hosts and joins their logs. Needs `--base` and `<PREFIX>_TRAIN_BURST`. Cannot be combined with a selection, `--resume` or `--shard`. |
| `--times <log>` | With `--hosts` only: step times the split is picked from. |
| `--shard <k>/<n>` | Runs part `k` of `n` (`n` is 2 or 3) of a split batch. Needs `--only` or `--except`; cannot be combined with `--from` or `--resume`. The `--hosts` driver passes it. |

Output: `scope: all`, `base: <rev> (<source>)`, notes, a `batch-plan:` line and one `batch-step: <run|skip|held|missing> <label>` line per planned step, the step result lines, and `check-result:`. Each step also prints a `progress:` line on stderr as it ends. A green full run prints `batch-green: head=<sha> base=<sha> plan=<digest> steps=<n>` and writes `HEAD` to `target/xtask/last-batch`.

Exit 0 when nothing failed, 1 otherwise, 2 on a usage or setup error.

### `check heavy`

```text
cargo xtask check heavy
```

Takes no arguments. Runs the manifest's `heavy` steps: the heavy-tier tests from `paths.heavy_tests` (train sections excluded) with nextest's `heavy` profile and `--run-ignored all`, then the heavy report, which prints each test's time and fails on an entry that matched no test, then the full fuzz smoke when a `fuzz-all` step lists `heavy`. An empty heavy tier is an error.

### `check linux`

```text
cargo xtask check linux [pr|batch]
```

Runs `check pr` (the default) or `check batch` inside the builder image. It builds `paths.dockerfile` (default `Dockerfile`) as `<prefix>-builder:<tag>`, where `<prefix>` is `repo.env_prefix` in lower case with `_` turned into `-`, and `<tag>` is a digest of the build context, `paths.factory_env`, `rust-toolchain.toml` and the tool pin file. It then runs `<factory_env> cargo xtask check <tier>` with the checkout mounted at `/work` and a named volume `<prefix>-linux-target` at `/work/target`. Manual only. A failed Docker command, a red gate included, exits 2.

### `precheck`

```text
cargo xtask precheck [--base <ref>]
```

The quick half of `check pr`: the manifest's `precheck` steps for the same diff, one after another. Detached steps run first, then the chain steps, which are skipped when the scope is `none`. It stops at the first failure and prints `precheck failed: <step>` on stdout and stderr. It prints `scope:` and one `step <label>: ok (<s>s)` line per passed step. Exit 0, 1 or 2.

### The run log

Every `check pr`, `check batch` and `precheck` run writes a structured log for callers that need the failing step, its output or its failed tests without parsing the text above. The file is `<target dir>/xtask/last-run.jsonl` (`$CARGO_TARGET_DIR`, else `<root>/target`), or the path in `<PREFIX>_RUN_LOG` (relative to the workspace root). Each run overwrites it and prints `xtask: run log <path>` once on stderr. A log that cannot be created is named on stderr and the run goes on without one. A manifest that does not load stops the command before the log opens.

The file holds one JSON object per line:

| `kind` | Fields |
| --- | --- |
| `run` | `command` (`check pr`, `check batch` or `precheck`), `head` (the checkout's `HEAD`, or null), `base` (`--base`, else `repo.main`; null for `check batch` without `--base`), `started_at`. |
| `step` | One per planned step, in plan order: `label`, `result` (`ok`, `fail`, `skipped`, `not_run`, `held`, or `warn` for a step that ended without a verdict), `started_at`, `ended_at`, `duration_s`, `exit_code` (null when no process ran or it ended on a signal or a deadline). A failed step adds `tail`, the last 50 lines of its stdout and stderr with colors removed (a process that exited non-zero ends it with `step <label>: <exit status>`), and `error` when the runner could not run it. A failed step whose command has a `nextest` argument adds `failed_tests`, each `<binary> <test>` from nextest's final `FAIL`, `TIMEOUT` or signal lines (retries excluded). |
| `result` | Last: `ok`, `failed`, `not_run`, `held` (the counts of `check-result:`), `exit_code` (0, 1 or 2), `warn` when a step warned, and `error` with the message of a setup error, which is still written when the run stops before any step. |

Times are UTC, `YYYY-MM-DDTHH:MM:SSZ`. A run killed mid-way leaves the header and the lines written so far, but no `result` line.

## Merging

Both merge forms need `gh` signed in to the repository and run `git` in the checkout. They post a commit status with context `required` on each PR head. Its description binds the verdict to the merged tree, the base tree and the gate log's SHA-256: `train:<tree12>,basetree:<tree12>,log:sha256:<digest>`. Logs go to `target/xtask/merge/`.

### `merge <pr>`

```text
cargo xtask merge <pr> [--merge --subject <text>]
```

Merges the PR head into the fetched base tip with `git merge-tree`, then runs `cargo xtask check pr --train --base <tip>` on that tree in a reused gate worktree. A `success` status already bound to the same tree and base tree is reused instead of gating again. With `--merge --subject <text>` and a green gate it squash-merges the PR with that subject (`gh pr merge --squash --delete-branch --match-head-commit`), retrying once when the base moved, and checks that main's tree is the gated tree.

Exit 0 green (and merged, with `--merge`), 1 for a conflict, a red gate, a base that moved twice or a tree mismatch, 2 on a setup error.

### `merge --train`

```text
cargo xtask merge --train <pr>... --subjects <file>
                  [--merge [--heavy] [--batch-result <file> --batch-tree <tree>]]
                  [--owner-approved <pr>[,<pr>...]]
```

Gates an ordered list of PRs, all on one base (a PR may be stacked on another PR's branch in the train). Groups are built and gated together. A red group splits in half until the red PR is isolated; PRs stacked on a red PR are held.

| Flag | Effect |
| --- | --- |
| `<pr>...` | The PR numbers, in merge order. Each at most once. |
| `--subjects <file>` | One squash subject per PR, each line ending in `(#<pr>)`. Lines match PRs by number. No empty lines, no carriage returns, no repeats, no number outside the train. |
| `--merge` | Merges each green group after its gate. Without it the train only gates, accumulating green groups. |
| `--heavy` | With `--merge`: after a run that merged anything, runs `cargo xtask check heavy` on the new main tip in the gate worktree. |
| `--batch-result <file>` and `--batch-tree <tree>` | Together, with `--merge`, at depth one: the merge queue's checked result and the 40-hex tree it checked. The first group may land on that evidence without a train gate. See [gates.md](gates.md#reusing-a-batch-result-in-the-merge-train). |
| `--owner-approved <prs>` | Keeps the named PRs in the train when they change the merge sources. Use it only when the PR carries a comment quoting the owner's approval. |

A PR that changes `crates/xtask/src/merge.rs`, `merge_train.rs`, `merge_queue.rs` or `merge_spec.rs` is dropped unless `--owner-approved` names it. A PR with 3000 or more changed files is refused, since the files list may be truncated.

After a run that merged at least one PR, the train runs `worktree gc --apply` once and prints its transcript. A gc failure is a warning.

Exit 0 when every PR was gated green (and merged, with `--merge`), 1 when the train did not finish (a PR dropped or red, or a stop after the base moved or the tree did not match), 3 when `--heavy` was red or could not run (3 wins over 1), 2 on a setup error.

#### Remote gates and depth

| Variable | Effect |
| --- | --- |
| `<PREFIX>_TRAIN_BURST` | Path of an executable burst launcher. When set, the train gate runs remotely as `<burst> run -- cargo xtask check pr --train --base <tip>`, unless the merged tree selects no crate (light tier), which gates locally. Unset or not executable: the gate runs locally. |
| `<PREFIX>_TRAIN_GATE` | `local` forces the local gate; `remote`, empty or unset does not. Anything else is an error. |
| `<PREFIX>_TRAIN_DEPTH` | `1` (default), `2` or `3`. Depth 2 or 3 runs a speculative queue that gates several prefixes at once; it needs `--merge`, a remote gate and an executable `<PREFIX>_TRAIN_BURST`. `--batch-result` runs only at depth one. |

A remote gate runs with `BURST_MACHINE_EXIT=1`. Burst exit 75 means nothing ran: the single-PR gate falls back to the local gate, and a train slot parks. Exit 76 is a lost result. Exit 77 is a machine failure: the train retries the same checkout once on a fresh host and, on a second 77, holds the train with both logs named.

## Workspace checks

### `doctor`

```text
cargo xtask doctor
```

Prints one line per check, `ok|FAIL|warn <check> <found> <expected>`:

- `rustc-release`: the first `rustc` on `PATH` is the `rust-toolchain.toml` channel when that is an exact release. For a named channel such as `stable` it is at or above the workspace `rust-version`.
- `rustc-sysroot`: its sysroot is under `RUSTUP_HOME` (default `~/.rustup`).
- `msrv`: `[workspace.package] rust-version` in `Cargo.toml` and `msrv` in `clippy.toml` agree, and with an exact release channel both equal its major.minor.
- `nightly`: the toolchain named in `paths.nightly` is installed (a warning when missing; a dated nightly does not count as the floating `nightly`), with `miri`, `rust-src` and `llvm-tools` (a failure when one is missing).
- `tool-<name>`: every tool in `paths.tools`, with the version found. A missing tool names its install command: `FAIL` for `cargo-nextest`, `warn` for any other.
- `container`: `docker info` reports at least 4 CPUs and 8 GiB. Warn only.

Exit 1 when any line is `FAIL`.

### `command-table`

```text
cargo xtask command-table [--check]
```

Rewrites the block between `<!-- command-table:start ... -->` and `<!-- command-table:end -->` on `paths.command_page` with a table of every command, forwarded ones included. With `--check` it compares instead and exits 1 when the page is stale. The `command-table` role runs the same check in a gate.

### `notices`

```text
cargo xtask notices [--check]
```

Regenerates `THIRD_PARTY_NOTICES.md` with cargo-about 0.9.3, starting from `<product.dir>/Cargo.toml`, with `about.toml` and `about.hbs` at the root. With `--check` it regenerates into a scratch file and compares. Problems print as `notices: <problem>` on stderr; exit 1 when there are any. Needs `[product]`.

### `bench-check`

```text
cargo xtask bench-check --body <file> [--root <dir>] [--strict]
```

Reads a PR body and finds benchmark claims: a number with a time or rate unit (`12.3 ns`, `4 GiB/s`) on a line that says `bench`, `benchmark` or `criterion`. A claim is backed when a file under `paths.bench_outputs` or an experiment's `results/` holds the same number to the precision the body wrote. It prints one warning per unbacked claim and a summary line. Exit 0, or 1 with `--strict` when any claim is unbacked. `--root` searches another checkout.

### `host-drift`

```text
cargo xtask host-drift <before.json> <after.json> [--allow-host-drift]
```

Compares two host calibration files. Every probe within 5% on the same `arch` and `kernel_tier` exits 0. A probe between 5% and 15% warns on stderr and exits 0. A probe over 15%, or a mismatched `arch` or `kernel_tier`, exits 2 unless `--allow-host-drift` is given, which turns it into a warning. Usage, file and schema errors exit 2.

### `vet-summary`

```text
cargo xtask vet-summary
```

Prints the third-party dependency count from `Cargo.lock` and the exemption count from `supply-chain/config.toml`.

### `build product`

```text
cargo xtask build product [--target <triple>] [--print-flags]
```

Builds `[product]` in release with `--locked` for `x86_64-unknown-linux-gnu` or `aarch64-unknown-linux-gnu`. On a Linux host of either architecture `--target` defaults to the host; anywhere else it is required. It refuses to run with `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS` or `CARGO_BUILD_RUSTFLAGS` set, and keeps `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`. `--print-flags` prints the `CARGO_TARGET_<TRIPLE>_RUSTFLAGS=...` line instead of building. The exit code is Cargo's, or 1 when Cargo was killed by a signal.

## Fuzzing

These commands read the workspace's `fuzz/` directory: `fuzz/fuzz_targets/<target>.rs`, `fuzz/corpus/<target>/`, `fuzz/inventory/*.toml` and `fuzz/Cargo.toml`, plus `[fuzz] delegated` from the manifest. They need the nightly in `paths.nightly`.

| Command | What it does |
| --- | --- |
| `fuzz-smoke` | Validates the decoder inventory and runs every fuzz target for 60 seconds. |
| `fuzz sync` | Regenerates the `[[bin]]` blocks of `fuzz/Cargo.toml` from the targets and prints whether it rewrote the file. |
| `fuzz-soak <target>... [--seconds N]` | Runs the named targets for N seconds each (default 600) and prints one line per target. |

## Results

These commands read `[results]` ([manifest.md](manifest.md#results-optional)). A `<name>` is a covered folder's path relative to the root, or a part of that path that only one covered folder has, such as `alpha` for `labs/alpha/results`.

### `results record`

```text
cargo xtask results record <name>
```

Copies every data file of the covered folder to `results.store` under `sha256/<digest>` and writes the folder's manifest from them, sorted by path. Data files are the regular files below the folder except the manifest, `.gitignore` files and partial copies. A file store skips a key it already holds at the same size. A file the old manifest listed that is gone locally is dropped from the list. A symbolic link is an error. Prints `results record <folder>: <n> files, <bytes> bytes, <n> copied to the store`.

### `results fetch`

```text
cargo xtask results fetch <name>|--all [--force]
```

Downloads every file the folder's manifest lists, from the store the manifest names, to a partial file beside the target. A download whose size or SHA-256 differs from its entry is deleted and refused with `sha256 mismatch`; the target is left as it was. A local file that already matches is kept. A local file that differs is refused, unless `--force` replaces it with the verified download. `--all` fetches every covered folder that holds a manifest. Prints `results fetch <name>: <n> downloaded, <n> already present`.

### `results check`

```text
cargo xtask results check
```

Reads the files git tracks. Prints `results check: <problem>` on stderr for each tracked file in a covered folder other than its manifest and `.gitignore` files, and for each manifest that does not parse or holds a malformed entry: an absolute path or one with `..`, a path listed twice, a SHA-256 that is not 64 lowercase hex digits, a bad key or store. Exit 1 when there is any problem. With no `results.covered` it passes and reads nothing.

## Worktrees

```text
cargo xtask worktree gc [--dry-run | --apply] [--max-age-mins N]
```

Lists the checkout's git worktrees with a `keep` or `reap` decision and a reason. The default is a dry run; `--apply` removes the ones marked `reap`. A worktree younger than `--max-age-mins` (default 120) is never a candidate. It keeps the primary checkout, the current directory, locked or dirty worktrees, `main` and `master`, and anything it cannot prove safe, such as a branch named by a live claim or a branch whose PR is still open. A clean branch worktree is reaped when its `HEAD` is merged into the base, or when a finished PR holds every commit. A clean detached worktree is reaped only when its directory has a throwaway name. Live claims are read from the comments of open issues labeled `status:in-progress`, through `gh`; an incomplete answer keeps everything. Exit 1 when a removal failed, 2 on a usage error.

## Forwarded commands

Every command in the manifest's `[forward] commands` runs as:

```sh
cargo run --locked --quiet [--release] -p <forward.package> -- <command> <args>...
```

`--release` is added for commands in `forward.release`, and for every command when xtask itself is a release build. The exit code is the command's, or 2 when it was killed by a signal.

## Environment variables

### Read by any command

| Variable | Effect |
| --- | --- |
| `XTASK_MANIFEST` | A manifest file to read when the workspace has no `.config/xtask.toml`. |
| `TESTSLOT` | When set and non-empty, `check pr`, `check batch`, `check heavy`, `check base-red`, `fuzz-smoke` with no arguments, and the train's private remainder worker re-run themselves as `$TESTSLOT -- <xtask> <args>`. A `check` run with an unknown `--` flag is not wrapped, so it fails with the usage error directly. |
| `XTASK_UNDER_TESTSLOT` | Set to `1` on the wrapped run so it does not wrap again. |
| `CARGO` | The Cargo that cargo steps run. A step whose first argument is `+<toolchain>` runs `cargo` from `PATH` so rustup reads the toolchain. |
| `CARGO_TARGET_DIR` | The gate's target directory. Steps with a `target_dir` build in a subdirectory of it. Default `target`. |
| `CARGO_BUILD_JOBS` | When set, it wins over a step's `jobs`. |
| `XTASK_RESULTS_AWS` | The program an `s3://` results store runs instead of `aws`. |

### Deadlines

| Variable | Default | Steps |
| --- | --- | --- |
| `XTASK_SHELL_STEP_DEADLINE_SECS` | 600 | `deadline = "shell"` |
| `XTASK_TEST_STEP_DEADLINE_SECS` | 3600 | `deadline = "test"` |
| `XTASK_EXPERIMENT_STEP_DEADLINE_SECS` | 1800 | `deadline = "experiment"` |
| `XTASK_BASE_RED_DEADLINE_SECS` | 900 | `deadline = "base-red"` |
| `[deadline.<class>] env` | `secs` | `deadline = "<class>"` |

The value is a positive whole number of seconds. Anything else prints a warning and the default applies.

### `<PREFIX>_*` variables

`<PREFIX>` is the manifest's `repo.env_prefix` (default `XTASK`). With `env_prefix = "ACME"`, `<PREFIX>_TRAIN_BURST` is `ACME_TRAIN_BURST`.

| Variable | Read by | Effect |
| --- | --- | --- |
| `<PREFIX>_TRAIN_BURST` | `merge`, `check batch --hosts` | The burst launcher for remote gates and split batches. |
| `<PREFIX>_TRAIN_GATE` | `merge` | `local` forces the local gate. |
| `<PREFIX>_TRAIN_DEPTH` | `merge --train` | Speculative queue depth, 1 to 3. |
| `<PREFIX>_MERGE_DIR` | `merge` | Where gate and scratch worktrees go. Default: the system temp directory. |
| `<PREFIX>_GATE_TARGET_CAP_GIB` | `merge` | The size cap of a reused gate worktree's `target/`, in GiB (default 40). Over it the whole `target/` is removed before the next gate. |
| `<PREFIX>_GATE` | gate processes | Set to the gate worktree path on every process a merge gate starts, so a later gate can find and stop leftovers. Its presence also turns the test cache off. |
| `<PREFIX>_TRAIN_*`, `<PREFIX>_QUEUE_*` | test cache | Any variable with these prefixes turns the test cache off. |
| `<PREFIX>_TEST_*`, `<PREFIX>_OWNER_RUN` | test cache | Part of every test cache key. |
| `<PREFIX>_RUN_LOG` | `check pr`, `check batch`, `precheck` | Where the [run log](#the-run-log) goes instead of `<target dir>/xtask/last-run.jsonl`. |

The variable named by `repo.seeds.env` sets the batch seed count. The variable named by `product.test_env` is set for the suites that run the staged product binary.

### Tuning and measurement

| Variable | Effect |
| --- | --- |
| `XTASK_GATE_MEASURE=1` | Prints step timing lines on stderr while a gate runs. |
| `XTASK_GATE_SCHEDULE` | `serial`, `scratch` or `warm`: how `check pr` starts its early Cargo builds. `serial` turns them off, and the test build beside the product build too. |
| `XTASK_GATE_SPLIT` | `1`, `2` or `3`, with `XTASK_GATE_SCHEDULE=scratch` or `warm`. |

### Set by xtask for its children

| Variable | When |
| --- | --- |
| `RUSTDOCFLAGS=-D warnings` | Steps with `rustdocflags = true`. |
| `CARGO_PROFILE_TEST_DEBUG=none`, `CARGO_PROFILE_TEST_SPLIT_DEBUGINFO=off`, `CARGO_PROFILE_TEST_STRIP=symbols` | Cargo `test`, `nextest` and `mutants` steps on macOS, so large test binaries load and no dSYM is written. |
| `CARGO_TERM_COLOR=always` | Cargo steps when stderr is a terminal and the variable is unset. |
| `XTASK_BATCH_EVIDENCE_RUN`, `XTASK_BATCH_EVIDENCE_SHA256` | The batch step that reads evidence. |
| `BURST_MACHINE_EXIT=1`, `BURST_LOST_EXIT=76`, `BURST_COPYBACK_JUNIT=pr`, `BURST_GATE_MERGE_STREAMS=1`, and `BURST_ARCH=x86_64` when the SIMD step is triggered | The remote train gate's burst call. |
