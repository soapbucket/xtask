# Changelog

Releases of xtask, newest first. Each entry names the manifest changes and the changed commands, flags and exit codes a workspace has to know about before it moves its pin. See [docs/releasing.md](docs/releasing.md).

## 0.1.6

- `check pr` builds the test step's binaries beside the product build on a host with at least 32 CPUs and 64 GiB of memory, partial runs (`--only`, `--except`) included. No manifest change; the plan and the result lines stay the same. `XTASK_GATE_SCHEDULE=serial` builds them in turn as before.
- The crate version is 0.1.6.

## 0.1.5

- `check batch --only` and `--except` start a state from another head, base or plan over instead of refusing it; `--from` still refuses. A single-step check on a reused checkout no longer fails on the last batch's state.
- The crate version is 0.1.5.

## 0.1.4

- Manifest: `[results]` with `manifest` (default `results.toml`), `store` (a `file://` or `s3://` URL prefix) and `covered` (globs of folders whose data files are listed, not committed), and the step key `fetch_results`. All default off.
- New commands: `results record <name>` copies a covered folder's data files to the store under content keys and writes its manifest (path, size, SHA-256, key); `results fetch <name>|--all [--force]` downloads and verifies every listed file and refuses a SHA-256 or size mismatch; `results check` exits 1 on a committed data file in a covered folder or a malformed manifest. An `s3://` store runs `aws s3 cp` (or `XTASK_RESULTS_AWS`); its errors mask ARNs and account numbers.
- A gate step with `fetch_results = true` runs after one `results fetch --all` per run; a failed fetch fails the step.
- The crate version is 0.1.4.
- Manifest: in the step-args layout, `[packages] hosted_drill` is renamed `feature_build` and the `[enginecheck]` table is renamed `[checker]`. The old names still load; a manifest that sets both names of one key is refused.
- Manifest: `repo.worktree_throwaway`, name prefixes beside the built-in ones of the detached worktrees `worktree gc` may remove. The built-in list drops a prefix only one workspace used; that workspace now lists it here.
- Manifest: `[gate] step_secs`, estimated seconds by step label for `check batch --hosts`. The built-in estimates no longer name any workspace's crates; a workspace that relied on them lists its own rows here.
- Manifest: `fuzz.memory_heavy` now defaults to no targets. A workspace whose fuzz targets need the higher memory limits lists them.
- The repository's fixtures, tests and docs use made-up names only. The guard test is now `no_workspace_names` and keeps the names it checks as SHA-256 digests.
- Manifest: `paths.xtask_pin` (default `.config/xtask-pin.toml`), `paths.xtask_pin_companions` and `paths.xtask_parity = { pr, all, batch }`, and the `xtask-parity` role. A diff that changes only the pin, its companions and the goldens plans the clean-tree steps and a built-in `xtask-parity` step instead of the full tier; the step compares this build's three clean-tree `--plan-only` outputs with the goldens and is skipped with a note when `paths.xtask_parity` is unset. A pin change with any other path plans as before. A step other than the parity step may not be named `xtask-parity`.
- Gate builds carry no debug info: every gate Cargo step, and the readiness query, runs with `CARGO_PROFILE_DEV_DEBUG=0` and `CARGO_PROFILE_TEST_DEBUG=0` unless the caller set them. `[gate] debug_info = true` keeps the profiles' debug info. This default is on: it changes no verdict and makes the build smaller and faster.
- Manifest: `[gate] per_crate_compile = "all" | "divergent"` (default `all`). `divergent` skips a crate's own `build-compile` and `test-compile` passes when the features `cargo tree` resolves for it alone match the workspace lint's build.
- Manifest: `[gate] doctests = "all" | "found"` (default `all`). `found` runs the doctests only on crates whose library sources hold a code fence or a `doc` attribute.
- Manifest: `[gate.beside] = { cpus, memory_gib }` caps how many beside steps run at once by host CPUs and memory and sets `CARGO_BUILD_JOBS` for a beside step with its own target directory. No cap without it.
- Step-args layout: a step takes `target_dir` and `jobs`, so a step off the critical path can run beside the chain in a target directory of its own.
- Tests: the fixture's clean-tree `check pr`, `check pr --all` and `check batch` plans are kept as goldens under `testdata/fixture/.config/plans/` (`XTASK_BLESS=1` rewrites them).
- Step-args layout: `[repo]`, `[paths]` and `[packages]` take every schema 1 key of the same table, and `[gate]` and `[forward]` pass through. Before, a layout manifest with `paths.command_page` failed every command with `unknown field command_page`.
- Step-args layout: a step whose deadline names a `[deadlines.<class>]` with no `secs` has no deadline; before, the manifest was refused.
- Tests: `step_args_manifest` loads a made-up layout manifest that sets every key the layout accepts in every command that reads the manifest, and checks it sets each key the loader knows.
- Manifest: `paths.experiment_inputs`, the files in an experiment folder its Cargo build reads (default `src/**`, `tests/**`, `benches/**`, `examples/**`, `build.rs`, `Cargo.toml`, `Cargo.lock`, `.cargo/**`). Only a change to one, or to a file the experiment's sources name, plans its build and test steps; results, pinned data and result manifests no longer do.
- The experiment steps of one gate build in one shared directory under `<target>/xtask/` instead of a fresh one each, so shared path dependencies compile once per gate. Experiments with the same package name and version still build apart.

## v0.1.3 (Dec 18 2026)

- Manifest: xtask also reads the step-args layout of `.config/xtask.toml`, a manifest with no `schema` key that lists each step's argument rows (`[[step.args]]`), a `[defer]` list and `[deadlines.<class>]` tables. The loader derives each step's tiers and role from its command shape and placeholders ([docs/manifest.md](docs/manifest.md#the-step-args-layout)).
- Manifest: the step keys `readiness = { package, query, file }` (a `run` step the workspace's own binary says cannot run on this host is skipped, with the release build it starts after) and `unlisted` (an on-demand step the batch lists only with its flag), and `changed.optional` (the step runs with no matching changed file too).
- `check pr --plan-only` also prints `pr-step:` and `pr-identity:` lines, and `check batch --plan-only` the full plan's `batch-step:` and `batch-identity:` lines.
- The heavy-tier file needs a `budget_s` on each entry only when the manifest plans a `heavy-changed` step.
- Manifest: `paths.full_train`, `packages.inputs`, `packages.inventory_tests` with the `inventory-tests` role and `{inventory_filter}`, `fuzz.memory_heavy` (read by the fuzz smoke; the built-in list without it), and a per-command `package` in `[forward] commands`. In the step-args layout: `[repo] seeds`, the `[paths]` scope keys, `[packages] inputs`, `[checker] forward` (then named `[enginecheck]`), and the step keys `with_all`, `when_contains` and `seeds`. Every key defaults to the earlier behavior.

## v0.1.2 (Dec 17 2026)

- Merge gate: `merge --train ... --manifest <file>` keeps the checked heads and parent graph through bisection (#6); an `advisories` step role checks dependency advisories in every merge gate (#12); a refusal names the verified minimum fixed release (#8); changed heavy tests run once in the merge gate within a declared `budget_s` (#13, partly).
- `check pr`, `check batch` and `precheck` write a structured run log, `<target dir>/xtask/last-run.jsonl` or `<PREFIX>_RUN_LOG`: a header, one line per step with its result, times, exit code, and for a failure its output tail and nextest's failed tests, then the result. They print `xtask: run log <path>` on stderr.
- Docs: README, `docs/manifest.md`, `docs/commands.md`, `docs/gates.md`, `docs/releasing.md` and this changelog.
- `check batch` plans every step of the train plan `check pr --train --base <from>` builds for the batch's diff (the union plan), so a green batch can stand in for the train gate. A train step whose label the batch holds with another command gets a `train-<digest>` target, or is refused when its role uses the target. Each `batch-step:` line has a `batch-identity:` record.
- Manifest: `[durability]` (`globs`, `tokens`) and the step key `deferred`. Plain `check pr` leaves `deferred` steps to `check batch` on a diff with no durability path and prints `deferred to batch: <label>`.
- Manifest: the `named-tests` and `named-report` roles. `check pr` takes `--tests touched|scope` and `--test-name <crate::path::test>`, and every non-rules run prints a `tests:` line.
- `companion-tests` no longer has a path trigger: it runs beside the test step on every diff that plans one outside scope `none`, and every batch plans one.
- `--plan-only` prints the deferred steps after the plan with the status `deferred`.

## v0.1.0 (2026-12-17)

The first release as a standalone tool. Tag `v0.1.0` is commit `082542a`. The crate versions still read `0.0.0`.

### Imported and made workspace-agnostic

- xtask and gatekit were imported from the workspace they were built in, at upstream commit `a8896d6e8` (`9b136b3`).
- Every workspace fact now comes from `.config/xtask.toml`, schema 1 (`5da1ba0`): the refs and the environment variable prefix, the paths xtask reads or classifies, package roles, the product binary, forwarded commands, feature matrices, train deferrals, fuzz delegation, deadline classes and every gate step. A missing or invalid manifest is an error that names the file and the key.
- The merge and test cache variables are now `<PREFIX>_*`, with `<PREFIX>` from `repo.env_prefix` (default `XTASK`).
- Commands the manifest lists under `[forward]` run as `cargo run -p <package> -- <command>`.
- `cargo-xtask` drops the leading `xtask` argument Cargo passes, so an installed binary works as `cargo xtask <command>`.
- The tests read a synthetic fixture workspace (`crates/xtask/testdata/fixture`) through `XTASK_MANIFEST`. The tests that read a real checkout were deleted (`014f9bb`).
- A guard test fails when a file under `crates/` names the source workspace's crates or paths (`e8fd038`).

### Manifest-driven steps

- The step catalog (`check/steps.rs`) is built from `[[step]]` entries. `check pr`, `precheck`, `check pr --rules`, `check batch` and `check heavy` expand them in manifest order.
- A step either has a `role`, which xtask knows how to build (lint, compile, docs, nextest, fuzz, Miri and others), or runs its own `cmd`. Triggers are manifest data: `when`, `when_crates`, `when_contains`, `changed`, `requires`, `light_only`, `with_all` and `demand`.
- Code refers to a step by its role, not its name.

### Removed

- Six checks were dropped, with their subcommands, gate steps and tests (`909ba49`): config-inventory, doc-contract, quality, served-lint, parity, and the mutants support (`mutants-diff`, `check batch --mutants` and the mutants profile).
- Modules specific to the source workspace left the tool (`a2d33f5`). Their subcommands (`research-index`, `scorecard`, `stamp-check`, `sdk`, `api-check`, `docker-check`) and gate steps (`stamp-check`, `scorecard`, `research-index`, `api-check`, `docker-check`, `workspace-layout`) went with them.

### Ported from the source workspace after the import

Each commit names its upstream commit in its subject line.

- `5eccbdc`: three flaky check runner tests fixed; scratch directories come from the shared `TempDir`.
- `936b9c0`: no dSYM bundles on macOS test builds. Test steps set the test profile's debug to `none` and split-debuginfo to `off` beside the symbol strip.
- `c4960d0`: `check pr` compiles each crate once per profile. When the test step selects one package, its `test-compile` step runs the test arguments with `--no-run`, and a duplicate `doc-default` step is left out.
- `2955abe`: `merge --train --merge` takes `--batch-result <file> --batch-tree <tree>` and lands the tree the batch check passed, running only the train steps outside the batch's coverage.
- `e05ac38`: a bad SIMD record still fails the batch check, whatever order the modes start in.
- `6924788`: independent `check pr` steps run in parallel. Each step's output is printed as one block, in plan order.
- `082542a`: the companion suite's trigger in the fixture covers a nested module directory.
