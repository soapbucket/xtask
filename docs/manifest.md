# The workspace manifest: `.config/xtask.toml`

Every fact xtask knows about the workspace it gates comes from `.config/xtask.toml` at the workspace root. This page lists every table and key of schema 1, as `crates/xtask/src/config.rs` reads them.

## Loading rules

- xtask finds the root by walking up from the current directory to the nearest directory that holds `rust-toolchain.toml` (`gatekit::find_root`), then reads `<root>/.config/xtask.toml`.
- When that file does not exist and `XTASK_MANIFEST` names a file, xtask reads that file instead. The xtask test suites use this to point at the fixture workspace.
- Every table rejects unknown keys. A missing file, a parse error, an unknown key or a wrong type is an error that starts with `.config/xtask.toml:` and names the key. The command exits 2.
- After parsing, the loader checks the rules the types cannot state:
  - `schema` must be `1`.
  - `repo.env_prefix` must be non-empty and hold only upper-case ASCII letters, digits and `_`.
  - Each `[[step]]` needs a `name` with no spaces or commas, a non-empty `tier`, and one of `role`, `cmd` or `ignored`.
  - No two steps share both `name` and `target`.
  - `after`, `reads` and `ignored.build.prebuild` must name declared steps.
  - `deadline` must name a built-in class or a `[deadline.<class>]` table.
  - A step with `role = "feature-matrix"` needs a `matrix` that names a `[feature_matrix.<package>]` table.
  - `results.manifest` must be a file name with no `/`, `results.store` a `file://` or `s3://` URL, and each `results.covered` glob relative with no empty, `.` or `..` part.
- `help`, `host-drift` and `worktree` run without a manifest. Every other command needs one.

Paths in the manifest are relative to the workspace root unless the key says otherwise. Globs match path components: `*` matches within one component, `**` matches any number of whole components, and a glob ending in `/**` matches everything below its directory (`config::glob_match`).

## What the workspace must also provide

The manifest is not the only input. xtask also reads these, whatever the manifest says:

- `rust-toolchain.toml` with `toolchain.channel`, at the root.
- Every crate one directory below `crates/`, as `crates/<dir>/Cargo.toml`. The crate graph (`check/graph.rs`) reads only that layout, and a path dependency that resolves to no crate there is an error.
- `[workspace.package] rust-version` in the root `Cargo.toml` and `msrv` in `clippy.toml`, for `doctor`.
- A nextest config with a `pr` profile and a `heavy` profile that write `junit.xml`. xtask reads `target/nextest/pr/junit.xml` and `target/nextest/heavy/junit.xml`.
- `THIRD_PARTY_NOTICES.md`, `about.toml` and `about.hbs` for `notices`, `supply-chain/config.toml` for `vet-summary`, and `fuzz/` for the fuzz commands, when the workspace uses those commands.

A crate can opt into the train tier with `[package.metadata.gate] tier = "train"` in its own `Cargo.toml`. A train-only crate that the diff does not touch is linted but not tested by `check pr` when it is in scope only as a dependent. A crate that is not train-only may not depend on one that is. Any other value of `tier` is an error.

## Top level

| Key | Type | Required | Default | What it does |
| --- | --- | --- | --- | --- |
| `schema` | integer | yes | none | Must be `1`. |
| `[repo]` | table | no | all defaults | Refs, the batch base and the environment variable prefix. |
| `[paths]` | table | no | all defaults | Files and directories xtask reads or classifies. |
| `[packages]` | table | no | empty lists | Packages with a gate role. |
| `[product]` | table | no | none | The product binary the end-to-end tests run. |
| `[forward]` | table | no | none | Commands `cargo xtask` forwards to a workspace binary. |
| `[feature_matrix.<package>]` | tables | no | none | Isolated feature sets linted one at a time. |
| `[[train_deferred]]` | array of tables | no | empty | Over-budget tests a train-tier package defers. |
| `[fuzz]` | table | no | none | Settings the fuzz inventory reads. |
| `[durability]` | table | no | empty lists | Durability and format paths: a diff that touches one keeps every `deferred` step in plain `check pr`. |
| `[deadline.<class>]` | tables | no | none | Deadline classes beside the built-in ones. |
| `[[step]]` | array of tables | no | empty | The gate steps, in plan order. A manifest with no steps plans no step. |

## `[repo]`

| Key | Type | Default | What it does |
| --- | --- | --- | --- |
| `main` | string | `"origin/main"` | The base `check pr` and `precheck` diff from when no `--base` is given. |
| `batch_base` | string | none | The shared batch base branch. Only named in the error `check batch` prints when it finds no base. |
| `batch_base_cmd` | array of strings | `[]` | The command `check batch` runs, from the root, to read the batch base when no `--base` is given. See below. |
| `batch_base_publish` | string | none | The command a person runs to publish the batch base. Only named in that same error. |
| `env_prefix` | string | `"XTASK"` | The prefix of the `<PREFIX>_*` variables the merge train and the test cache read. See [commands.md](commands.md#environment-variables). |
| `worktree_throwaway` | array of strings | `[]` | Name prefixes of detached worktrees `worktree gc` may remove, beside the built-in `rev-`, `oc-`, `xtask-gate-` and `wt-rev-`. |
| `batch_memory_gib` | integer | none | The memory a `check batch` host needs, in GiB. A Linux host whose `/proc/meminfo` reports less is refused. An unreadable `MemTotal`, or no value here, lets the batch run. |
| `[repo.seeds]` | table | none | The seed count a `{seeds}` argument takes. |
| `[repo.test_cache]` | table | none | The cross-checkout test cache of a gate host. |

`batch_base_cmd` must print a 40-character lowercase hex commit alone on stdout and a line `batch base: <sha> (<source>)` on stderr. A failed command, any other stdout, or no source line is not a base. `check batch` then falls back to `target/xtask/last-batch`, the commit the last full green batch recorded. With neither, it stops and asks for `--base`.

### `[repo.seeds]`

| Key | Type | Required | What it does |
| --- | --- | --- | --- |
| `env` | string | yes | The variable that overrides the count. Its value must be a positive whole number. |
| `default` | integer | yes | The count when the variable is unset. |

Only `check batch` reads the count. It replaces `{seeds}` in step commands and is passed in the environment of steps with `seeds = true`. Without `[repo.seeds]` the count is 0.

### `[repo.test_cache]`

All three keys are required strings.

| Key | What it does |
| --- | --- |
| `dir` | The private cache directory. |
| `user` | The account the gate launcher runs as. |
| `launcher` | The absolute path of the immutable launcher binary that alone may open the cache. |

The cache only opens on Linux, when the process runs under the AppArmor profile `<launcher file name> (enforce)`, as `user` (not root), from the executable at `launcher`, with root-owned, non-writable parent directories, on a local ext4, xfs or btrfs file system (`check/test_cache/store.rs`). On any other host the cache stays off and the gate runs every test. See [gates.md](gates.md#the-test-cache).

## `[paths]`

| Key | Type | Default | What it does |
| --- | --- | --- | --- |
| `tools` | string | `".config/tools.toml"` | The tool pin file. See below. |
| `nightly` | string | `".config/nightly-toolchain"` | A file holding the name of the pinned nightly toolchain, used for Miri, the fuzz targets and the SIMD step. |
| `heavy_tests` | string | `".config/heavy-tests.toml"` | The heavy-tier test list. A change to this file selects every train-only crate. |
| `command_page` | string | none | The page that holds the generated command table. `command-table` and the `command-table` role need it. |
| `link_allowlist` | string | none | Anchors the `doc-links` check may leave unresolved. An entry no link uses fails the check. |
| `bench_outputs` | array of strings | `[]` | Directories of committed bench output that `bench-check` searches, beside each experiment's `results/`. |
| `experiments` | string | `"experiments"` when unset | The folder of one-off experiment crates outside the Cargo workspace. |
| `factory_env` | string | none (`env` is used) | The shell script `check linux` runs `cargo xtask check <tier>` through inside the container. It is also a build input of the image tag. |
| `dockerfile` | string | none (`Dockerfile` is used) | The builder image's Dockerfile for `check linux`. Its directory is the build context. |
| `cache_inputs` | array of strings | `[]` | Paths whose content keys every test cache entry. |
| `doc_ref_markers` | array of strings | `[]` | Top-level directories whose files a crate reads by path. A changed file there selects only the crates whose sources name it. |
| `path_markers` | array of strings | `[]` | Top-level directories and root files a crate may name by path. xtask records the crates that name them as readers. |
| `ref_files` | array of strings | `[]` | Root files a crate may name. xtask records a crate as a reader when its source names one. |
| `unscoped` | array of globs | `[]` | Paths that select no crate unless one reads them: docs, specs, scripts with their own steps. Any other path outside every crate directory widens the scope to the whole workspace. |
| `scripts` | array of globs | `[]` | Scripts the light tier checks directly. They count as unscoped too. |
| `experiment_inputs` | array of globs | `src/**`, `tests/**`, `benches/**`, `examples/**`, `build.rs`, `Cargo.toml`, `Cargo.lock`, `.cargo/**` | The files, relative to one experiment's folder, its Cargo build reads. A change to one plans that experiment's build and test steps. Any other file in the folder (results, pinned data, result manifests, docs) plans none, unless the experiment's own sources name it in `include!`, `include_str!`, `include_bytes!` or `#[path = ...]`. |
| `full_train` | array of globs | `[]` | Paths whose change runs every scoped train-only crate in full, as the heavy tier file does: the gate's own tooling, whose tests read the whole workspace. |
| `xtask_pin` | string | `".config/xtask-pin.toml"` | The file that pins the xtask build the workspace runs. A diff that changes it and nothing else but its companions and the parity goldens plans the short gate ([gates.md](gates.md#a-pin-only-diff)). |
| `xtask_pin_companions` | array of globs | `[]` | Files a pin change may carry and still plan the short gate, such as the shim that runs the pinned build. |
| `xtask_parity` | table `{ pr, all, batch }` | none | The golden clean-tree plans the `xtask-parity` step compares: the whole stdout of `check pr --plan-only --base HEAD`, `check pr --all --plan-only --base HEAD` and `check batch --plan-only --base HEAD`. All three keys are required. Without the table the step is skipped with `no parity goldens (paths.xtask_parity)`. |

### The tool list

`paths.tools` lists the tools as `tool = "*"` in three tables: `[pr]`, `[batch]` and `[on-demand]`. Any other table is an error, and an entry outside a table fails `doctor`. No version is pinned or compared: any installed version runs, and `doctor` reports the one it finds. The gate does not read this file. A step's tool is its `tool` key, or the tool its role always runs (`cargo-nextest` for `heavy-tests`, `cargo-fuzz` for `fuzz` and `fuzz-all`, `cargo-about` for `notices`). When the tool does not run, a step whose tool is `cargo-nextest`, or an `advisories` step, fails as missing and no later chain step starts; any other step is skipped with `skipped: tool <name> not installed; install: <command>`, and the later steps still run. A missing nightly toolchain or Miri skips its step the same way.

`doctor` asks a `cargo-<x>` tool for `cargo <x> --version`, then `cargo-<x> --version`. It asks any other tool for `<tool> --version`, dropping a `-cli` suffix (`typos-cli` runs `typos`).

```toml
[pr]
cargo-nextest = "0.9.150"
taplo-cli = "0.10.0"

[batch]
cargo-deny = "0.20.2"

[on-demand]
cargo-fuzz = "0.13.2"
```

### The heavy-tier file

`paths.heavy_tests` lists tests that are over the 30 second per-test budget when run alone. One section per nextest binary id, one `"test name" = "reason"` line per test. `check pr` leaves these tests out and `check heavy` runs exactly them. A `[train."<binary>"]` section lists train-tier tests, which `check pr` leaves out unless it runs with `--train` or `--all`, or the diff widens the scope to every crate.

```toml
["alpha::it"]
"model::exhaustive_check" = "74 s alone: exhaustive model check; per PR, model::smoke covers it"

[train."beta::it"]
"latency::full_table" = "train only: 40 s on one slot"
```

## `[packages]`

Every key is an array of package names and defaults to `[]`.

| Key | What it does |
| --- | --- |
| `testing_unifiers` | Crates whose regular dependencies turn the `testing` feature on in other crates. Each gets its own `build-compile` step so the workspace lint keeps production features. |
| `train_pr` | Train-tier packages that still run their non-heavy tests when they are in scope only as dependents. `[[train_deferred]]` tests are left out for them. |
| `cache_sibling_walkers` | Packages whose own tests read sibling crates, so their test cache key covers every crate. |
| `build_script_ok` | Packages whose build script the test cache trusts: the cache keys its output by the sources. |
| `inputs` | A table from package name to globs: a changed path matching one selects that package, and the crate whose directory holds the path, as touched, so their tests and their dependents' run. A package the workspace graph does not hold is ignored. |
| `inventory_tests` | Full test paths an `inventory-tests` step runs; its `{inventory_filter}` is `test(=<path>) \| ...` over them. |

## `[product]`

The binary the end-to-end tests run. `build product`, `notices` and the `product-build` role need it.

| Key | Type | Required | What it does |
| --- | --- | --- | --- |
| `package` | string | yes | The package that builds it. |
| `dir` | string | yes | That package's directory. `notices` runs cargo-about on `<dir>/Cargo.toml`. |
| `bin` | string | yes | The binary target. |
| `test_package` | string | no | The package whose tests run the binary. The gate builds the binary once, before the first suite that tests this package. |
| `test_env` | string | no | The variable that points those tests at the staged binary. The gate sets it, as an absolute path, only for a step that reads the staged binary, and removes it from every other step. |
| `run_readers` | array of strings | no | The `run` steps that run the staged binary too. When a batch plans one, it builds the binary once, right after the release check and the run prebuild beside it, and a filtered batch that keeps the run keeps the build. |
| `heavy_readers` | array of tables | no | `{ binary, name }` for each heavy-tier test that runs the staged binary. `check heavy` builds it before the heavy suite when it runs one of them. |

## `[forward]`

Commands `cargo xtask` runs as `cargo run --locked --quiet [--release] -p <package> -- <command> <args>`. They appear in `--help` and in the generated command table.

| Key | Type | Required | Default | What it does |
| --- | --- | --- | --- | --- |
| `package` | string | yes | none | The package whose binary runs the commands. |
| `commands` | array of tables | no | `[]` | One `{ usage, summary, package }` per command. The first word of `usage` is the command name. `package`, when set, runs that command in another package than `forward.package`. |
| `release` | array of strings | no | `[]` | Command names that always build in release. A release build of xtask forwards every command in release. |

## `[feature_matrix.<package>]`

The table name is the package whose feature sets are linted one at a time. A step with `role = "feature-matrix"` and `matrix = "<package>"` expands to one step per set, named `<step name>-<set name>`. Each runs `cargo clippy --locked -p <package> --lib --no-default-features [--features <features>] -- -D warnings`, and only when the package is in scope.

| Key | Type | Required | Default | What it does |
| --- | --- | --- | --- | --- |
| `group` | string | yes | none | The background group the set steps share. They run one at a time on one thread, in the target directory `<gate target>/<group>`. |
| `jobs` | integer | no | `4` | `CARGO_BUILD_JOBS` for the group, unless the caller set it. |
| `workspace` | string | no | none | Comma-separated features the scoped cargo steps add with `--features` when the package is in scope. `{features}` expands to the same flags. |
| `joins_before` | array of strings | no | `[]` | Step names the chain waits at until the group has finished. |
| `sets` | array of tables | yes | none | One `{ name, features }` per set. Without `features` the set builds with `--no-default-features` alone. |

## `[[train_deferred]]`

Over-budget tests a package in `packages.train_pr` leaves out of `check pr` when it is in scope only as a dependent.

| Key | Type | Required | What it does |
| --- | --- | --- | --- |
| `binary` | string | yes | The nextest binary id, `<package>::<binary>`. |
| `test` | string | yes | The full path of the deferred test. |
| `stand_in` | string | yes | The full path of the test that still runs per PR. xtask reads it but does not use it; it records the per-PR coverage for reviewers. |

## `[fuzz]`

| Key | Type | Default | What it does |
| --- | --- | --- | --- |
| `delegated` | array of strings | `[]` | Source directories whose private decode, parse and verify functions count as decoders in the fuzz inventory. |
| `memory_heavy` | array of strings | none | Fuzz targets that run with `-rss_limit_mb=4096 -malloc_limit_mb=64` instead of `-rss_limit_mb=2048`. |

## `[durability]`

The paths whose diff keeps a plain `check pr` whole. On a diff with none of them, plain `check pr` leaves every step marked `deferred` to `check batch` and prints `deferred to batch: <label>` for each. `--train`, `--all` and a scope `none` diff keep them too, and an `--only` or `--from` that names one plans it. `check pr --tests touched` keeps the full test scope on such a diff. Each changed path is matched in lowercase.

| Key | Type | Default | What it does |
| --- | --- | --- | --- |
| `globs` | array of globs | `[]` | Durability and format paths, such as `crates/formats/**` or `fuzz/**`. |
| `tokens` | array of strings | `[]` | Whole path tokens, split on `/`, `_`, `.` and `-`, that make any path a durability path, such as `atomic` or `barrier`. |

## `[results]` (optional)

Large result files can stay out of the repository. Each covered folder commits a manifest that lists every data file's path, size, SHA-256 and store key, and the files themselves live in a store. Without `covered`, no folder is covered and nothing changes.

| Key | Type | Default | What it does |
| --- | --- | --- | --- |
| `manifest` | string | `"results.toml"` | The manifest's file name inside each covered folder. |
| `store` | string | none | The store's URL prefix: `file://<dir>` (a relative directory is read from the root) or `s3://<bucket>[/<prefix>]`. `results record` needs it. |
| `covered` | array of globs | `[]` | The covered folders, such as `labs/*/results`. A covered folder inside another one belongs to the outer folder. |

A manifest, as `results record` writes it:

```toml
store = "s3://example-bucket/results"

[[file]]
path = "run-1/latency.csv"
size = 48213
sha256 = "<64 lowercase hex digits>"
key = "sha256/<the same digits>"
```

`store` is the store the files were recorded to; `results fetch` reads from it, so a later change to `results.store` does not strand older manifests. `path` is relative to the covered folder. `key` is relative to `store`; `record` writes content keys, so two folders that hold the same bytes share one object. Every table rejects unknown keys.

A covered folder may also commit a `.gitignore`, so the data files stay untracked. Any other tracked file in it fails `results check`.

An `s3://` store runs `aws s3 cp --only-show-errors` (or the program in `XTASK_RESULTS_AWS`) with the caller's environment. xtask reads, stores and prints no credential. When the copy fails, the error carries the last 5 lines of the CLI's stderr with every ARN replaced by `<arn>` and every 12-digit number by `<account>`.

## `[deadline.<class>]`

A deadline class a step can name in `deadline`. Four classes are built in, and their variables always start with `XTASK_`, whatever `env_prefix` says:

| Class | Variable | Default |
| --- | --- | --- |
| `shell` | `XTASK_SHELL_STEP_DEADLINE_SECS` | 600 s |
| `test` | `XTASK_TEST_STEP_DEADLINE_SECS` | 3600 s |
| `experiment` | `XTASK_EXPERIMENT_STEP_DEADLINE_SECS` | 1800 s |
| `base-red` | `XTASK_BASE_RED_DEADLINE_SECS` | 900 s |

| Key | Type | Required | What it does |
| --- | --- | --- | --- |
| `env` | string | yes | The variable that overrides the deadline, in seconds. |
| `secs` | integer | yes | The default, in seconds. |

An override that is not a positive whole number prints a warning and the default applies. A step with no `deadline` has none.

## `[[step]]`

One table per gate step, in plan order. Each tier walks the list in order and plans the steps whose `tier` includes it. [gates.md](gates.md) explains how the planner and the driver use these keys.

| Key | Type | Default | What it does |
| --- | --- | --- | --- |
| `name` | string | required | The name on the output line, in `--only`, `--except` and `--from`, and in the batch state. No spaces or commas. |
| `tier` | array of strings | required | The tiers that plan it: `pr` (`check pr`), `precheck`, `rules` (`check pr --rules`), `batch` (`check batch`), `heavy` (`check heavy`). |
| `lane` | string | `"chain"` | `chain`: in order on the serial chain. `beside`: on its own thread once the chain reaches it. `detached`: on its own thread from the start. |
| `deadline` | string | none | A deadline class: built in, or a `[deadline.<class>]`. |
| `role` | string | none | What xtask builds for the step. See the role list below. |
| `cmd` | array of strings | `[]` | The command. A first word of `cargo` runs Cargo; anything else is a program and its arguments. |
| `target` | string | none | What the step runs on, printed after its name: `step <name> <target>`. |
| `ignored` | table | none | A `cargo test --test it -- --ignored` step. See below. |
| `passes` | integer | none | The libtest pass count an ignored-test step must report. Without it a renamed test passes with `0 passed`. |
| `when` | array of globs | `[]` | Changed paths that plan the step. With `when` and `when_contains` both empty the step plans on every diff. |
| `deferred` | boolean | `false` | Plain `check pr` leaves it to `check batch` unless the diff touches a `[durability]` path. `--train`, `--all` and the batch plan it. |
| `when_crates` | array of strings | `[]` | Packages one of which must be in scope, or the step is not planned. |
| `when_contains` | array of strings | `[]` | Text in a changed `.rs` file that plans the step too. A deleted `.rs` file always counts. |
| `skip` | string | none | When the step's triggers do not fire, it shows as `skipped: <skip>` instead of being left out. |
| `changed` | table `{ globs = [...], optional = false }` | none | `{changed}` expands to the changed files that still exist and match these globs. With none, the step is not planned, unless `optional = true`, when `{changed}` expands to nothing. |
| `requires` | string | none | A file that must exist for the step to plan. |
| `light_only` | boolean | `false` | Planned only on the light tier and in `--rules`. |
| `with_all` | boolean | `false` | `check pr --all` plans it as if every path had changed. |
| `after` | string | none | A step this one starts after, when both are planned. Its deadline then covers only its own work. |
| `reads` | array of strings | `[]` | Steps whose batch evidence this one waits for. |
| `evidence_args` | array of strings | `[]` | Arguments added when every step in `reads` runs in the same batch. `{evidence}` expands to `target/xtask/batch-evidence`. |
| `evidence` | boolean | `false` | Its passing stdout is kept as batch evidence for a step that `reads` it. Such a step never reuses a cached verdict. |
| `group` | string | none | A background group: members run one at a time on one thread. |
| `fail_note` | string | none | A note printed with the failure. |
| `target_dir` | string | none | A Cargo target directory of its own, under the gate's target directory (`CARGO_TARGET_DIR` or `target`). |
| `jobs` | integer | none | `CARGO_BUILD_JOBS` for a step with its own `target_dir`, when the caller set none. |
| `demand` | string | none | The `check batch --<demand>` flag that plans it. Without the flag the batch shows it as `skipped: on demand (--<demand>)`. |
| `env` | table of strings | `{}` | Variables set for the step's command, whatever its phase. For example a fixed build stamp keeps a shared build from rebuilding when `HEAD` moves. An entry with a `target` sets them for that target only. |
| `tool` | string | none | The tool the step runs beyond cargo. Any installed version runs; a missing one skips the step, or fails it when it is `cargo-nextest`. An entry with a `target` sets the tool for that target only. |
| `rustdocflags` | boolean | `false` | Runs with `RUSTDOCFLAGS="-D warnings"`. |
| `seeds` | boolean | `false` | Passes the `repo.seeds.env` variable to the step when it is set. |
| `matrix` | string | none | The `[feature_matrix.<package>]` a `feature-matrix` step expands. |
| `readiness` | table `{ package, query, file }` | none | A `run` step's host check: `cargo run -q -p <package> -- --root <root> <query> [<text of file>]`, run from the root, replies `{"reason": <text or null>}`. A reason plans the step as skipped with it, and the `run-prebuild` step it starts after is not planned. |
| `unlisted` | boolean | `false` | Without its `demand` flag the batch lists no line for it, not even a skip. |
| `fetch_results` | boolean | `false` | The step reads result files. Before a gate (`check pr`, `check batch`, `precheck`) starts it, xtask runs `results fetch --all` once for the run. A failed fetch fails the step without starting it and prints `results: <why>`. See [`[results]`](#results-optional). |

### Placeholders in `cmd`

| Placeholder | Expands to |
| --- | --- |
| `{base}` | The base the diff is from. Replaced inside any word. |
| `{seeds}` | The batch seed count (0 outside `check batch`). Replaced inside any word. |
| `{features}` | `--features <list>` from the in-scope feature matrices' `workspace` values, or nothing. Must be a whole word. |
| `{changed}` | The files the `changed` globs select. Must be a whole word. |

The comment on `cmd` in `config.rs` also lists `{nightly}`, but the planner does not expand it in step commands.

### `ignored`

| Key | Type | Required | What it does |
| --- | --- | --- | --- |
| `filters` | array of strings | yes | The test name filters. |
| `tail` | array of strings | no | Arguments after the filters, such as `--exact` or `--test-threads=1`. |
| `build` | `"shared"` or table | yes | `"shared"` reuses the package and feature selection of the `tests` step. A table `{ package, profile, prebuild, target_dir }` builds one package with that Cargo profile in its own target directory; `prebuild` names a step with `role = "ignored-prebuild"` that compiles it with `--no-run` first. |
| `reusable` | boolean | no, `false` | With a shared build, the result may come from the test cache. |

Ignored-test steps run only in `check batch`.

### Roles

A step without a role runs its `cmd`. A step with a role tells xtask what to build or how to treat it. Code finds steps by role, so a manifest can name them freely.

| Role | What xtask does |
| --- | --- |
| `lint` | `cargo clippy` over the scoped packages, all targets, `-D warnings`. |
| `feature-matrix` | One clippy step per `[feature_matrix]` set. |
| `release-check` | `cargo check --release --lib --bins --tests` over the scoped packages. |
| `build-compile` | Lib clippy for the directly touched crates and `cargo check` for their dependents, one step per crate. Also plans `test-compile`. |
| `test-compile` | `cargo check --tests` per scoped crate. Planned by `build-compile`. |
| `doc` | Workspace rustdoc. Also plans `doc-default` and `test-doc` per crate with a `testing` feature. |
| `doc-default` | Rustdoc of one `testing` crate with default features. |
| `test-doc` | Rustdoc of one `testing` crate with `testing` on. |
| `tests` | The nextest suite. See [gates.md](gates.md#the-test-step). |
| `test-budget` | The per-test time report on the `pr` JUnit file. Warns past 30 s, flags past 90 s, never fails. |
| `doctests` | `cargo test --doc` over the scoped packages. |
| `companion-tests` | A second nextest suite from `cmd`, beside the main one, on every diff that plans the main suite outside scope `none`. Every batch plans one: the train's command when the train plan has it. |
| `named-tests` | The tests `check pr --test-name` names, from `cmd`, under the `named` nextest profile. Planned only with `--test-name`. |
| `inventory-tests` | `cmd`, with `{inventory_filter}` from `packages.inventory_tests`, on the full `check pr` tier when the package its `-p` names is not in scope. |
| `named-report` | Checks that every `--test-name` test is in the `named` report. Runs in process. |
| `product-build` | Builds `[product]` once, before the first suite that reads it. |
| `notices` | The third-party notices compare, from `cmd`. Runs in process under `--rules`. |
| `diff-check` | Whitespace check against the merge base. |
| `command-table` | Checks the generated command table on `paths.command_page`. |
| `doc-links` | Checks Markdown link anchors under the root. |
| `base-red` | The changed tests on the merge base, with `check pr --base-red`. Report only. |
| `experiments` | Builds each live experiment crate whose build inputs (`paths.experiment_inputs`) the diff touches (`check pr`). The experiment steps of one gate build in one directory under `<target>/xtask/`, removed when they end, so the path dependencies they share compile once; two experiments with the same package name and version each build in a directory of their own, since they would share Cargo fingerprints. It also builds, with no test step, each other live Rust experiment with a `Cargo.lock` whose build reads a changed file. `check pr` does this only for a file the experiment's sources name in `include!`, `include_str!`, `include_bytes!` or `#[path = ...]` (followed through named sources) and prints `experiment reach: <name> (<first changed input>)` for each. `check batch` also does it, once per batch, for an experiment its diff reaches through cargo path dependencies: a file under one of them (followed transitively, not their `tests/`, `benches/`, `examples/` or Markdown), or the root `Cargo.toml` when a dependency lies outside `paths.experiments`. |
| `experiments-test` | Tests each touched live experiment crate. |
| `experiments-test-budget` | The time report of one experiment's tests. |
| `experiments-archive` | `git cat-file -e` for each archived experiment's commit (`check batch`). |
| `fuzz` | The fuzz targets the change affects (`check batch`). |
| `fuzz-all` | The full fuzz smoke (`check batch`, `check heavy`). |
| `miri` | Miri over each changed crate that can hold unsafe code (`check batch`). |
| `simd` | Runs `cmd` twice, with `miri` and `native` appended, when its triggers fire. |
| `heavy-tests` | The heavy-tier nextest run (`check heavy`). |
| `heavy-report` | The heavy-tier report (`check heavy`). |
| `run` | A run of the forwarded binary, from `cmd`. Runs share one target and follow `after` order. |
| `run-prebuild` | The release build the first `run` needs, from `cmd`, started beside the chain. |
| `ignored-prebuild` | The `--no-run` build an `ignored` step with its own build reads. |
| `xtask-parity` | On a pin-only diff, runs this build's three clean-tree plans and compares each with its `paths.xtask_parity` golden, byte for byte. Runs in process; the child runs write no run log. Built in as a detached `pr` step named `xtask-parity` with the `shell` deadline unless a step declares the role. No other step may take that name. |

`fuzz`, `fuzz-all`, `miri`, `experiments-archive`, `heavy-tests`, `ignored-prebuild` and `ignored` steps are expanded only by `check batch` (and `check heavy` for `heavy-tests` and `fuzz-all`). Listing them under `pr` plans nothing there.

## The step-args layout

A manifest with no `schema` key whose `[[step]]` tables carry argument rows (`[[step.args]]`), or that has a `[defer]` or `[deadlines]` table, is read in the step-args layout: the form a workspace writes when it copies its in-tree gate's constants. `crates/xtask/src/args_layout.rs` turns it into the schema 1 model above, so every planner rule is the same. Every table rejects unknown keys.

Besides the layout keys below, `[repo]`, `[paths]` and `[packages]` take every schema 1 key of the same table (`paths.command_page`, `paths.link_allowlist`, `repo.env_prefix`, `packages.cache_sibling_walkers` and the rest), with the schema 1 meaning and default, and the schema 1 `[gate]`, `[results]` and `[forward]` tables pass through whole. A `[forward]` table replaces the forwarding derived from `[e2e]` and `[checker]` (read under its old name `[enginecheck]` too), so the commands keep their usage lines and summaries in `--help` and the command table, and `forward.release` applies. A key neither the layout nor schema 1 knows is an error that names the table and the key.

| Key | What xtask makes of it |
| --- | --- |
| `[repo] default_base`, `nightly_toolchain`, `heavy_tests`, `seeds` | `repo.main`, `paths.nightly`, `paths.heavy_tests`, `repo.seeds`. |
| `[paths] unscoped`, `scripts`, `doc_ref_markers`, `path_markers`, `ref_files`, `full_train` | The schema 1 `[paths]` keys of the same names. |
| `[packages] inputs` | `packages.inputs`. |
| `[paths] durability_globs`, `durability_tokens`, `format_prefixes` | `[durability]`. A glob ending in `*` also matches below it; a prefix `p/` becomes `p/**`. |
| `[paths] root_config`, `api_files`, `notices_inputs`, `review_pack` | Accepted; the steps' own `triggers` carry what the planner needs. |
| `[packages] testing_unifiers`, `train_pr`, `train_deferred` | The schema 1 keys of the same names. |
| `[packages] product = { package, bin }` | `[product]`, with `dir = "crates/<package>"` and the first testing unifier as its test package. |
| `[packages] store`, `store_features` | The package whose `group` clippy steps form a `[feature_matrix]`, and that matrix's `workspace` features. |
| `[packages] fuzz` | A plain step that names it with `-p` runs only when it is in scope (`when_crates`). |
| `[packages] feature_build = { package, feature }` | The plain step that builds that package with that feature moves before the doctests. The old name `hosted_drill` is still read. |
| `[packages] inventory_tests`, `[fuzz] memory_heavy` | `packages.inventory_tests` for the `{inventory_filter}` step (role `inventory-tests`), and `fuzz.memory_heavy`. |
| `[checker] package`, `instr_pins`, `forward` | The `readiness` query (`instr-reason`, the pins file) of the run step that forwards `instr`, and the `cargo xtask` commands forwarded to that package. |
| `[e2e] forward` | The forwarded commands; the package is the `-p` of the first run step. |
| `[defer] steps` | `deferred = true` on those steps. |
| `[deadlines.<class>] env, secs` | `[deadline.<class>]`; a class with no `secs` is no deadline. A step's `deadline = "none"` is none. |

Each `[[step]]` has `name`, `lane`, `deadline`, `rules` (`include`, `skip` or `in_process:<runner>`), and optionally `in_process`, `group`, `fail_note`, `rustdocflags`, `precheck`, `triggers` (the schema 1 `when`), `with_all` (default: true with `triggers`, except for the `simd` step), `when_contains`, `seeds`, `passes`, `evidence`, `after`, `reads`, `target_dir`, `jobs` and `fetch_results` (the schema 1 keys; a step's own `target_dir` replaces the one the layout names for a companion suite or a run). Its role and tiers come from, in this order:

| Shape | Role and tiers |
| --- | --- |
| `in_process` or `rules = "in_process:<runner>"` | The runner's role: `command-table` and `doc-links` in every tier, `test-budget` (`experiments-test-budget` with `{target}`), `test-named-report` and `base-red` in `pr`, `diff-check` in `rules`, `heavy-report` in `heavy`, `fuzz` in `batch` on demand, `fuzz-all` in `batch` and `heavy`, unlisted without its flag, `notices` in `pr`, `precheck` and `rules`. |
| `{heavy_filter}` | `heavy-tests`, `heavy`. |
| `{named_filter}` | `named-tests`, `pr`. |
| `{shared_selection}`, or `--ignored` with `after` | An `ignored` step of `batch` on the shared build, or on the release build of the step it starts after (`-p`, `--profile`, `--target-dir`), which is `ignored-prebuild`. One on the chain is on demand (`--sustained`). |
| a row `when = "scope_all"` | `build-compile`, `pr` and `batch`. |
| a row `when = "!single_test_package"` | `test-compile`, `pr` and `batch`. |
| `{packages_tested}` | `tests`, `pr` and `batch`. |
| `clippy {packages}`, `check --release {packages}` | `lint` (`pr`, `precheck`, `batch`), `release-check` (`pr`, `batch`). |
| `doc {packages_built}`, `doc -p {target}` | `doc`, then `test-doc` with `--features` and `doc-default` without, `pr` and `batch`. |
| `test --doc` | `doctests`, `pr` and `batch`. |
| `miri` | `miri`, `batch`. |
| `<dir>/{target}/Cargo.toml` | `experiments-test` for nextest, else `experiments`, `pr`. |
| a program with `{sha}:` | `experiments-archive`, `batch`. |
| `{inventory_filter}` | `inventory-tests`, `pr`. |
| a program whose only argument is `{target}` | `simd`, `pr` and `batch`, planned on a change matching its `triggers` (default: the program) or a `.rs` change holding its `when_contains` text (default: x86 SIMD text); it moves after Miri. |
| `build -p <product package> --bin <product bin>` | `product-build`, `pr`. |
| `run -p <package> -- <forwarded command>` | `run`, `batch`; the step another run starts after is `run-prebuild`. |
| any other nextest row | `companion-tests`, `pr` and `batch`, in a target directory named after the step. |
| `clippy -p <store package>` with a `group` | One set of the `<group>` feature-matrix step. |
| anything else | A plain step: with `triggers`, `pr` (plus `precheck` when `precheck = true`, plus `rules` unless `rules = "skip"`); with `{changed_py}`, `{changed_sh}` or `{changed_text}`, `pr` and `rules`; a detached `rules = "include"` step before the first chain step, every tier, and after it, `rules` only; a program step, `pr`, planned when its script's directory changes unless it has `triggers`; a step that names `[packages] fuzz`, `pr`, `precheck` and `batch`; else `batch`. Several rows with different programs make one step per program, each with the program as its target. |

`{store_features}` is schema 1's `{features}`. `{changed_py}` and `{changed_sh}` list changed `scripts/**/*.py` and `scripts/**/*.sh`; `{changed_text}` lists changed `.md`, `.py` and `.sh` files on the light tier when the step's `.py` script exists; `{changed_readmes}` lists changed `<experiments>/*/README.md` and may list none.

## Minimal example

A workspace with crates `alpha` and `beta` that wants formatting, a workspace lint, the scoped compile and the tests:

```toml
schema = 1

[repo]
env_prefix = "ACME"

[[step]]
name = "fmt"
tier = ["pr", "precheck", "rules", "batch"]
lane = "detached"
cmd = ["cargo", "fmt", "--all", "--check"]

[[step]]
name = "clippy"
role = "lint"
tier = ["pr", "precheck", "batch"]

[[step]]
name = "build-compile"
role = "build-compile"
tier = ["pr", "batch"]

[[step]]
name = "test-compile"
role = "test-compile"
tier = ["pr", "batch"]

[[step]]
name = "test"
role = "tests"
tier = ["pr", "batch"]
deadline = "test"
tool = "cargo-nextest"
```

The files under the default `[paths]` must still exist where a command reads them: `check batch` and `check heavy` read `.config/nightly-toolchain` every run, and `doctor` reads it and `.config/tools.toml`.

## Complete example

Every table, with made-up crates `alpha` (the server), `beta` (a storage crate with feature sets), `gamma` (end-to-end tests) and `delta` (a train-tier crate):

```toml
schema = 1

[repo]
main = "origin/main"
batch_base = "origin/batch/base"
batch_base_cmd = ["python3", "-I", "scripts/batch_base.py"]
batch_base_publish = "python3 -I scripts/batch_base.py --publish"
env_prefix = "ACME"
batch_memory_gib = 64

[repo.seeds]
env = "ACME_SEEDS"
default = 100

[repo.test_cache]
dir = "/var/lib/acme/xtask-test-cache"
user = "acme-gate"
launcher = "/usr/local/libexec/acme-gate"

[paths]
tools = ".config/tools.toml"
nightly = ".config/nightly-toolchain"
heavy_tests = ".config/heavy-tests.toml"
command_page = "docs/commands.md"
link_allowlist = "docs/link-allowlist.txt"
bench_outputs = ["docs/measurements"]
experiments = "experiments"
factory_env = "scripts/env.sh"
dockerfile = "docker/Dockerfile.builder"
cache_inputs = ["scripts/env.sh"]
doc_ref_markers = ["docs"]
path_markers = ["scripts", "docker"]
ref_files = ["THIRD_PARTY_NOTICES.md"]
unscoped = ["docs/**", "experiments/**", "**/*.md", "docker/**"]
scripts = ["scripts/**/*.py", "scripts/**/*.sh"]

[packages]
testing_unifiers = ["gamma"]
train_pr = ["delta"]
cache_sibling_walkers = ["gamma"]
build_script_ok = ["beta"]

[product]
package = "alpha"
dir = "crates/alpha"
bin = "alphad"
test_package = "gamma"
test_env = "GAMMA_ALPHAD"

[forward]
package = "gamma"
release = ["soak"]
commands = [
  { usage = "demo [--seed N]", summary = "Runs the end-to-end demo" },
  { usage = "soak --hours N", summary = "Runs the soak test" },
]

[feature_matrix.beta]
group = "clippy-beta"
jobs = 4
workspace = "beta/s3"
joins_before = ["test"]
sets = [
  { name = "no-features" },
  { name = "s3-only", features = "s3" },
]

[[train_deferred]]
binary = "delta::it"
test = "latency::full_table"
stand_in = "latency::small_table"

[fuzz]
delegated = ["crates/beta/src"]

[deadline.soak]
env = "ACME_SOAK_DEADLINE_SECS"
secs = 7200

[[step]]
name = "fmt"
tier = ["pr", "precheck", "rules", "batch"]
lane = "detached"
cmd = ["cargo", "fmt", "--all", "--check"]

[[step]]
name = "hygiene"
target = "typos"
tier = ["pr", "precheck", "rules", "batch"]
lane = "detached"
deadline = "shell"
tool = "typos-cli"
cmd = ["typos"]

[[step]]
name = "command-table"
role = "command-table"
tier = ["pr", "precheck", "rules", "batch"]
lane = "detached"

[[step]]
name = "doc-links"
role = "doc-links"
tier = ["pr", "precheck", "rules", "batch"]
lane = "detached"

[[step]]
name = "clippy"
role = "lint"
tier = ["pr", "precheck", "batch"]

[[step]]
name = "clippy-beta"
role = "feature-matrix"
matrix = "beta"
tier = ["pr", "precheck", "batch"]
lane = "beside"

[[step]]
name = "release-check"
role = "release-check"
tier = ["pr", "batch"]
fail_note = "release profile does not compile"

[[step]]
name = "build-compile"
role = "build-compile"
tier = ["pr", "batch"]

[[step]]
name = "test-compile"
role = "test-compile"
tier = ["pr", "batch"]

[[step]]
name = "doc"
role = "doc"
tier = ["pr", "batch"]
rustdocflags = true

[[step]]
name = "doc-default"
role = "doc-default"
tier = ["pr", "batch"]

[[step]]
name = "test-doc"
role = "test-doc"
tier = ["pr", "batch"]

[[step]]
name = "build-alphad"
role = "product-build"
tier = ["pr"]
deadline = "test"

[[step]]
name = "test"
role = "tests"
tier = ["pr", "batch"]
deadline = "test"
tool = "cargo-nextest"

[[step]]
name = "test-budget"
role = "test-budget"
tier = ["pr"]

[[step]]
name = "doctests"
role = "doctests"
tier = ["pr", "batch"]
deadline = "test"

[[step]]
name = "notices"
role = "notices"
tier = ["pr", "precheck", "rules"]
lane = "detached"
when = ["Cargo.lock", "about.toml", "about.hbs", "THIRD_PARTY_NOTICES.md"]
with_all = true
cmd = ["cargo", "xtask", "notices", "--check"]

[[step]]
name = "shell-syntax"
tier = ["pr", "rules"]
lane = "detached"
deadline = "shell"
changed = { globs = ["scripts/**/*.sh"] }
cmd = ["sh", "-c", "for f in \"$@\"; do bash -n \"$f\" || exit 1; done", "bash-n", "{changed}"]

[[step]]
name = "diff-check"
role = "diff-check"
tier = ["rules"]
lane = "detached"

[[step]]
name = "base-red"
role = "base-red"
tier = ["pr"]
lane = "beside"
deadline = "base-red"

[[step]]
name = "experiments"
role = "experiments"
tier = ["pr"]
lane = "detached"
deadline = "experiment"

[[step]]
name = "test-many-seeds"
tier = ["batch"]
lane = "beside"
deadline = "test"
passes = 1
evidence = true
seeds = true
ignored = { filters = ["model::many_seeds"], tail = ["--exact", "--nocapture"], build = "shared" }

[[step]]
name = "deny"
tier = ["batch"]
lane = "detached"
tool = "cargo-deny"
cmd = ["cargo", "deny", "check"]

[[step]]
name = "miri"
role = "miri"
tier = ["batch"]
lane = "detached"

[[step]]
name = "fuzz"
role = "fuzz"
tier = ["batch"]
demand = "fuzz"

[[step]]
name = "fuzz-all"
role = "fuzz-all"
tier = ["batch", "heavy"]
demand = "fuzz-all"

[[step]]
name = "test-heavy"
role = "heavy-tests"
tier = ["heavy"]
deadline = "test"

[[step]]
name = "heavy-report"
role = "heavy-report"
tier = ["heavy"]

[[step]]
name = "build-soak"
role = "run-prebuild"
tier = ["batch"]
lane = "beside"
target_dir = "gamma-beside"
jobs = 8
cmd = ["cargo", "build", "--release", "--locked", "-p", "gamma"]

[[step]]
name = "soak"
role = "run"
tier = ["batch"]
lane = "beside"
deadline = "soak"
after = "build-soak"
reads = ["test-many-seeds"]
evidence_args = ["--evidence", "{evidence}"]
target_dir = "gamma-beside"
jobs = 8
cmd = ["cargo", "run", "--locked", "-p", "gamma", "--", "soak", "--hours", "1", "--seeds", "{seeds}"]
```

The fixture at `crates/xtask/testdata/fixture/.config/xtask.toml` is a larger manifest that every planner test reads.

## `[gate]` (optional)

The Cargo schedule of every full gate.

| Key | Type | Default | What it controls |
| --- | --- | --- | --- |
| `schedule` | string: `serial`, `scratch` or `warm` | none (serial) | How the gate builds its test binaries before the steps run. |
| `split` | integer, 1 to 3 | 1 | How many parts the early test build is split into. |
| `lint_cache_gib` | integer | 16 | The most the warm leased lint directory keeps, in GiB. |
| `step_secs` | table of label to seconds | none | Estimated seconds for step labels, used by `check batch --hosts` to split the batch across hosts. Rows add to or replace the built-in estimates; a `--times` log overrides both. |
| `[gate.train_host]` | table: `cpus`, `arch` | none | The host where a train gate with no schedule still builds its tests early, for example `cpus = 32` and `arch = "aarch64"`. |
| `debug_info` | boolean | `false` | Whether gate builds keep the profiles' debug info. While it is `false`, every Cargo step of `check pr`, `check batch`, `check heavy` and `precheck`, and the plan-time readiness query, runs with `CARGO_PROFILE_DEV_DEBUG=0` and `CARGO_PROFILE_TEST_DEBUG=0`, unless the caller set them. Verdicts do not change; panic messages keep `file:line`, backtraces lose line numbers. |
| `per_crate_compile` | string: `all` or `divergent` | `all` | `divergent` keeps a package's own `build-compile` and `test-compile` passes only when the features Cargo resolves for it alone (`cargo tree -p <package>`, without and with dev-dependencies) differ, for some package the build reaches, from the workspace lint's build. The others show as `skipped: features match the workspace lint, which checks this crate`. It needs an undeferred `lint` step in the tier; a resolution that cannot be read keeps every pass. The single-package `--no-run` build of the test step always stays. |
| `doctests` | string: `all` or `found` | `all` | `found` runs the `doctests` step only on packages whose library may hold a doctest: a `.rs` file under `src/` with a code fence or a `doc` attribute, or a `[lib] path` outside `src/`. With none in scope the step shows as `skipped: no doctests in scope`. Under scope `all` the others are left out with `--exclude`, which changes the features Cargo unifies for the rest. |
| `[gate.beside]` | table: `cpus`, `memory_gib` | none | What one beside step may use. At most `min(host CPUs / cpus, host memory / memory_gib)` beside steps run at once, and at least one; a beside step with its own `target_dir` and no `jobs` gets `CARGO_BUILD_JOBS=<cpus>` unless the caller set it. Without the table every beside step starts when the chain reaches it. |

`XTASK_GATE_SCHEDULE` and `XTASK_GATE_SPLIT` override the table.
