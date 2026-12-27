# How the gates plan and run steps

xtask has five tiers, and each command plans one of them from the manifest's `[[step]]` list:

| Tier | Command | Diff and scope |
| --- | --- | --- |
| `pr` | `check pr` | The diff from `--base` or `repo.main`, scoped to the crates it touches. |
| `rules` | `check pr --rules` | The same diff, static steps only. |
| `precheck` | `precheck` | The same diff; runs serially and stops at the first failure. |
| `batch` | `check batch` | The whole workspace, diffed from the batch base. |
| `heavy` | `check heavy` | The whole workspace, no diff. |

Each tier walks `[[step]]` in manifest order and keeps the steps whose `tier` lists it. A step with a role is built by xtask; a step without one runs its `cmd`. The planner is in `crates/xtask/src/check/plan_pr.rs` and `plan_batch.rs`, the driver in `check/drive.rs`.

## Scope: which crates a diff selects

The diff is every path changed between the merge base of `HEAD` and the base, plus untracked files. `check/scope.rs` turns it into a scope: `none`, a list of crates, or `all`.

- A root config file (`Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `clippy.toml`, `rustfmt.toml`) or anything under `.cargo/` selects `all`. A root `Cargo.toml` or `Cargo.lock` change can narrow: xtask reads both files at the merge base and in the working tree and selects the crates the change reaches (a changed lock entry, a `[workspace.dependencies]` entry, a `default-members` change). Anything it cannot classify widens to `all` (`check/cargo_scope.rs`).
- A file in a crate directory selects that crate and every crate that depends on it, directly or not.
- A `.rs` file under a crate's `tests/` or `benches/` selects that crate and the crates that read it, without their dependents.
- A Markdown file in a crate directory selects only the crates that read it (through `include_str!`, rustdoc inclusion or a build script), and no crate when none does.
- A path that matches `paths.unscoped` or `paths.scripts` selects only the crates whose sources name it. The `paths.doc_ref_markers`, `paths.path_markers` and `paths.ref_files` keys tell the reader scan where to look.
- `paths.heavy_tests` selects every train-only crate.
- Any other path selects `all`, because nothing says what it affects.

### A pin-only diff

A diff that changes `paths.xtask_pin` and nothing else but files matching `paths.xtask_pin_companions` and the `paths.xtask_parity` goldens selects no crate. `check pr` plans what it plans for a clean tree, plus the `xtask-parity` step, which checks that the pinned build plans the clean tree's `check pr`, `check pr --all` and `check batch` exactly as the goldens record. The tier line names the files:

```text
scope: none
tier: light (xtask pin only: .config/xtask-pin.toml)
```

A pin change together with any other path, a companion without the pin, `--all` and `check batch` plan as they would without this rule. There the pin counts as a path no rule names, so it selects `all`.

The tier is `light` when the scope is `none` (an empty diff is light too) and `full` otherwise. The gate prints both:

```text
scope: alpha,beta
tier: full (crates/alpha/src/lib.rs is a Rust or Cargo input or unknown)
```

A crate marked `[package.metadata.gate] tier = "train"` is linted but not tested when it is in scope only as a dependent. The scope line shows it as `delta(clippy)`. It is tested in full with `--train`, with `--all`, and when one changed path alone selects `all` or is the heavy-tier file. A train-only package listed in `packages.train_pr` still runs its non-heavy tests, minus its `[[train_deferred]]` tests.

## Planning a step

For each step in the tier, in order:

1. In `check batch`, a step with `demand = "<word>"` is `skipped: on demand (--<word>)` unless the run passed `--<word>`.
2. A `light_only` step is planned only on the light tier and in `--rules`.
3. With `when_crates`, at least one listed package must be in scope.
4. With `when` or `when_contains`, a changed path must match a `when` glob, or a changed `.rs` file must contain a `when_contains` string. A deleted `.rs` file counts, since it cannot be read. `check pr --all` triggers every `with_all` step. A step whose triggers do not fire is left out, or shows `skipped: <skip>` when it has `skip`.
5. With `requires`, the file must exist.
6. With `changed`, `{changed}` becomes the changed files that still exist and match its globs; with none, the step is left out.
7. Placeholders expand: `{base}`, `{seeds}`, `{features}`, `{changed}` ([manifest.md](manifest.md#placeholders-in-cmd)).
8. In plain `check pr`, a `deferred` step is left to `check batch` and printed as `deferred to batch: <label>`, unless the diff touches a `[durability]` path, the scope is `none`, the run is `--train` or `--all`, or an `--only` or `--from` names it.

Roles plan more than one step. `build-compile` plans lib clippy for the directly touched crates and `cargo check` for their dependents, plus `test-compile` per crate. With `[gate] per_crate_compile = "divergent"` a crate keeps those passes only when its features, resolved alone, differ from the workspace lint's build; with `[gate] doctests = "found"` the doctests run only on crates whose library may hold one ([manifest.md](manifest.md#gate-optional)). `doc` plans the workspace rustdoc, then `doc-default` and `test-doc` for each crate with a `testing` feature. `tests` plans the suite and its `test-budget`. `feature-matrix` plans one step per set. `simd` plans a `miri` and a `native` step.

Every planned step must have a catalog row (`check/steps.rs`), or the plan fails with `unknown gate step`.

## Lanes and what the driver does

The lane decides when a step starts:

| Lane | Kind | When it runs |
| --- | --- | --- |
| `chain` | run | In plan order on the serial chain. These steps share Cargo's build lock. The chain stops at the first failure: later chain steps print `not run`. |
| `beside` | beside | On its own thread when the chain reaches it, unless the chain has already failed. |
| `detached` | detached | On its own thread from the start. |

When the scope is `none`, chain steps print `held (scope none)` and count as ok. A step whose tool does not run is skipped with its install command (`skipped: tool <name> not installed; install: <command>`) and the later steps still run. A missing `cargo-nextest`, or a missing tool of an `advisories` step, fails as missing instead (`FAIL tool <name> not installed`), and no later step starts.

Other keys shape the run:

- `after = "<step>"`: when both are planned, the step starts only once that step has ended, so its deadline covers its own work.
- `reads = [...]`: in `check batch`, the step waits for each started evidence producer (`evidence = true`) before its clock starts. When every step it reads runs in the same batch, `evidence_args` are added with `{evidence}` set to `target/xtask/batch-evidence`.
- `group`: members run one at a time on one background thread. A feature matrix's group joins the chain before each step in its `joins_before`.
- `target_dir` and `jobs`: the step builds in `<gate target>/<target_dir>` with its own Cargo lock, and `CARGO_BUILD_JOBS=<jobs>` when the caller set none. A step off the critical path, such as the release check or the doctests, can run `beside` the chain this way.
- `[gate.beside]`: caps how many beside steps run at once by the host's CPUs and memory, and gives a beside step with its own target directory and no `jobs` that many CPUs. A beside group takes one slot per member as it runs.
- `deadline`: past it the step fails with `no exit within <n>s (<variable>)`. The `base-red` step is the exception: it stops its work and still ends ok. See [commands.md](commands.md#deadlines).

Each step's output goes to its own block, printed whole and in plan order once the step ends, so parallel steps do not interleave. Steps that use no Cargo target directory share a pool of one permit per core. A failed process prints its exit status and the last 2 KiB of stderr. The last line counts the results:

```text
check-result: ok=24 failed=0 not_run=0 held=0
```

The gate is green only when `failed` and `not_run` are 0. The merge commands read a gate log as green only when the process exited 0, the log holds exactly one `check-result:` line at column zero, nothing but blank lines and Cargo progress follows it, and it reads `failed=0 not_run=0` with `ok` at least 1 (`merge::is_green`). A partial run's trailing `partial:` line therefore reads as red.

## The test step

The `tests` role runs nextest.

- In `check pr` it runs the scoped packages with the `pr` profile and `--locked`, leaving out the heavy tier and the train tier through a `-E 'not (...)'` filter. `--train` adds `--retries 1`, and `--no-fail-fast` passes through. When the test step selects exactly one package, that package's `test-compile` step runs the same arguments with `--no-run`, so the test targets build once. The `test-budget` step that follows reads `target/nextest/pr/junit.xml` and warns for any test over 30 s and flags any over 90 s. It never fails the gate.
- In `check batch` it runs the whole workspace with the `pr` profile, `--no-fail-fast` and `--retries 1`. xtask adds no heavy-tier filter there; what the `pr` profile runs is up to the workspace's nextest config.
- `check heavy` runs exactly the heavy tier with the `heavy` profile and `--run-ignored all`.

When `[product]` has a `test_package`, the gate builds the product binary once, before the first suite that tests that package, and sets `product.test_env` to the staged binary for those suites.

In `check pr` on a host with at least 32 CPUs and 64 GiB of memory (a 64 GiB host reports about 61.6), the test step's binaries build while the product builds: the test step's own command with `--no-run` runs beside the product build, which has a target directory of its own. The tests start once both have ended. The plan, its order and its result lines are the same; the test step's seconds and its deadline cover its build and its run, and each build's output stays in its own step's block. A pass that comes after that deadline is a failure. The early build runs in a process group of its own. Whatever is left in that group ends when the build ends, when it is canceled, and when xtask is interrupted or killed. A process that leaves the group (`setsid`), such as the server of a compile cache, is not ended. When either build fails the gate stops: a failed product build ends the test build and everything in its process group, and a failed test build fails the test step after the product build has ended. The builds run in turn when the test step has no deadline, when a step it reads or follows, or a group it joins, has not ended by the time the product build starts, when both builds would use one target directory, on a smaller host, with `XTASK_GATE_SCHEDULE=serial` or `[gate] schedule = "serial"`, when the caller sets `CARGO_BUILD_JOBS` or a Cargo build directory, when the test cache is in use, and in `check batch`.

A test that failed and then passed on retry does not fail the gate. The merge commands read the JUnit report and print a `flake:` line for each one.

## The test cache

On a gate host set up for it (`[repo.test_cache]`), `check pr` and `check batch` can reuse a passing suite result from another checkout with the same content. It is keyed by the sources, the build inputs, `paths.cache_inputs`, the toolchain and the relevant environment (`<PREFIX>_TEST_*`, `<PREFIX>_OWNER_RUN`, `product.test_env` and the compiler variables).

The cache is off when:

- the run uses `--train`, `--rules`, `--base-red`, `--only`, `--except`, `--from`, `--resume` or `--no-test-cache`, or a `check batch` on-demand flag;
- the environment holds `<PREFIX>_GATE`, or any `<PREFIX>_TRAIN_*` or `<PREFIX>_QUEUE_*` variable (a merge gate);
- a step is held or missing, or the plan has no step named `test`;
- the host does not meet the launcher, user, AppArmor and file system checks in [manifest.md](manifest.md#repotest_cache).

When the cache is off for a reason worth knowing, the gate prints `test-cache: disabled (<reason>)` on stderr. A step with `evidence = true` never reuses a cached result.

## `check batch`

The batch gate runs at `HEAD` on a clean tree and diffs from the batch base: `--base`, else `repo.batch_base_cmd`, else `target/xtask/last-batch`. The diff only triggers path-based steps; the scope is always `all`. Miri runs on each changed crate that can hold unsafe code, and the fuzz step on the targets the change affects.

### State and the green record

The run takes `target/xtask/batch-state.lock` for its whole length, then keeps each step's latest result in `target/xtask/batch-state`:

```text
batch-state v2 head=<sha> base=<sha> plan=<digest>
ok clippy
start test
...
```

A step is marked `start` before it runs and `ok` or `fail` when it ends, and the whole file is rewritten each time. A full run starts the state over when the head, base or plan digest differs. An `--only` or `--except` run adds to the state of the same head, base and plan and starts any other state over (it never prints a green record, and a single-step check on a reused checkout would otherwise always find the last batch's state). A `--from` run resumes: it adds only to the state of the same head, base and plan and refuses any other. That is how a batch cut off partway is finished at the same head: run `--from <step>`, or `--from <step> --resume <log>` to seed the state from the cut-off run's log.

Once the state holds an ok result for every step of the full plan, a run that was not `--only` or `--except` prints the record on stdout:

```text
batch-green: head=<40 hex> base=<40 hex> plan=<64 hex> steps=<n>
```

The plan digest covers every `batch-step:` line the run printed. A green full run on a clone that can prove the base an ancestor of `HEAD` also writes `HEAD` to `target/xtask/last-batch`.

### Splitting across hosts

`check batch --hosts <2|3> --base <rev>` plans the full batch locally and runs `<PREFIX>_TRAIN_BURST run -- cargo xtask check batch --shard <k>/<n> ...` on each host at once. Shard 1 runs everything except the moved long steps (`--except`), and the other shards run `--only` their steps. The driver picks the split from built-in step times, or from `--times <log>`. Logs go to `target/xtask/batch-split/<head12>-<base12>-<pid>-<nanos>/`. The join prints `batch-green:` only when every shard exited 0, printed the same plan, and every `run` step passed exactly once. A failed, refused or lost shard leaves the batch red; there is no retry and no local fallback.

## Reusing a batch result in the merge train

A merge queue that already ran `check batch` on the exact tree the train will land can pass that result to the train, so the first group lands without a second full gate:

```sh
cargo xtask merge --train 101 102 --subjects subjects.txt --merge \
  --batch-result queue-result.json --batch-tree <40-hex tree>
```

`--batch-result` and `--batch-tree` go together, need `--merge`, and run only at depth one (`<PREFIX>_TRAIN_DEPTH` unset or `1`).

The result file is the queue's JSON export of its check:

```json
{
  "sha": "<40-hex checked commit>",
  "base": "<40-hex main commit the group was built on>",
  "verdict": "green",
  "rc": 0,
  "log": "/path/to/check-batch.log",
  "members": [
    { "number": 101, "head": "<40-hex head>" },
    { "number": 102, "head": "<40-hex head>" }
  ]
}
```

The train reads and verifies it once, before any status, gate or merge (`merge_train::accept`):

1. `verdict` is `green`, `rc` is 0, `sha` and `base` are full SHAs, and `members` is a non-empty list with no repeated number or head.
2. The log at `log` holds exactly one `batch-green:` record, naming `sha` as its head, after exactly one `batch-plan:` line and that many unique `batch-step:` lines whose digest matches the record (`check::batch_coverage`). The labels of the `run` steps are the covered steps.
3. The tree of `sha` equals `--batch-tree`. A different tree refuses the train outright.
4. The commit `len(members)` first parents below `sha` is `base`.

When a check other than step 3 fails, the train prints `batch result not used: <reason>` and gates as usual.

Only the first group may use the result, and only when it was built on `base` with the same members, in the same order, with the same heads, and its tree equals the checked tree. Otherwise the train prints `batch result not used: <reason>` (main moved, a member changed, another tree) and gates that group. Later groups, splits and rebuilds always gate.

When the group matches, the train runs the batch remainder instead of the gate. It plans `check pr --train --base <base>` with the same planner and keeps only the steps the batch did not cover (`plan_pr::steps_outside_batch`):

- A step is covered when the batch ran its label with the same arguments.
- The `lint`, `release-check`, `doc`, `doctests` and `simd` roles are covered by the batch step of the same label, since the batch ran them on the whole workspace.
- A scoped `build-compile` step for a crate outside `packages.testing_unifiers` is covered by the batch's workspace lint.
- The `tests` and `test-budget` steps are covered when the batch's test step ran the whole workspace with the `pr` profile and no filter or exclusion.
- Anything else stays, such as a command step that got the changed paths.

The remainder runs in the group's checkout through a private worker, `cargo xtask merge --batch-remainder <base> <covered labels file>`, built from that checkout. It prints `batch remainder step: <label>` per kept step, or `batch remainder: none` when nothing is left. It refuses (`refused: held steps hide a code change`) when a held step hides a change under `crates/` or to `Cargo.toml` or `Cargo.lock`.

The `required` status then binds to the tree, the base tree and the remainder log's digest, or the batch log's digest when no step ran. If main moves after the check and before the first squash, the train does not merge on the batch evidence: it rebuilds, gates once and stops.
