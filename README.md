# xtask

`xtask` is a gate and merge tool for a Rust workspace. A workspace pins one release of it and describes itself in `.config/xtask.toml`. xtask reads every workspace fact from that file: the crates, the paths, the gate steps, the environment variable prefix. It names no workspace of its own, so the workspace depends on xtask and xtask never depends on the workspace.

It runs:

- `check pr`, the gate for one pull request, scoped to the crates the diff touches;
- `check batch`, the whole-workspace gate for a batch of merges on main;
- `merge --train`, an ordered squash-merge train that gates each group and posts a `required` status;
- `doctor`, `precheck` and a set of smaller checks and release steps.

The repository holds two crates. `crates/xtask` is the binary and its library. `crates/gatekit` holds the readers xtask shares with workspace tests (`find_root`, `read`, the TOML error helpers, `tempdir`, `libtest`, `civil`, `container_common`, `host_calibration`, `fuzz_inventory`).

## Install and pin

Install the tagged release the workspace pins (`OWNER` is the account that hosts this repository), then link `cargo-xtask` to it so `cargo xtask <command>` works:

```sh
cargo install --git https://github.com/OWNER/xtask --tag v0.1.0 --locked xtask
ln -sf xtask ~/.cargo/bin/cargo-xtask
```

Cargo runs `cargo-xtask` with `xtask` as its first argument, and the binary drops it (`crates/xtask/src/main.rs`). So `xtask check pr` and `cargo xtask check pr` do the same thing.

Record the tag in the workspace (a pin file, a setup script or its docs) so every machine installs the same one. `cargo xtask doctor` checks the workspace's own tools, not the xtask version, so the pin is the workspace's job. [docs/releasing.md](docs/releasing.md) covers moving a pin.

A workspace can also depend on the tag from a small shim crate and call `xtask::run(std::env::args().skip(1))`; the library holds the command dispatch and `main.rs` is a thin call to it.

## Quick start

Run xtask from anywhere inside the workspace. It walks up to the nearest directory that holds `rust-toolchain.toml` and reads `.config/xtask.toml` there.

```sh
cargo xtask doctor                     # toolchain and listed tools against what is installed
cargo xtask precheck                   # fmt, hygiene and lint for the diff; stops at the first failure
cargo xtask check pr                   # the PR gate, diffed from repo.main
cargo xtask check pr --rules           # only the static checks, no compile and no tests
cargo xtask check batch --base <rev>   # the whole-workspace batch gate
cargo xtask merge --train 101 102 --subjects subjects.txt --merge
```

Each gate prints `scope:` and `tier:` lines, one `step <name>: <result>` line per step, and a last line `check-result: ok=<n> failed=<n> not_run=<n> held=<n>`. It exits 0 when every step passed, 1 when a step failed and 2 on a usage or setup error. Each `check pr`, `check batch` and `precheck` run also writes a JSON-lines run log, `target/xtask/last-run.jsonl`, with every step's result and a failed step's output tail and failed tests ([docs/commands.md](docs/commands.md#the-run-log)).

## Commands

| `cargo xtask` followed by | What it does |
| --- | --- |
| `check pr` | The PR gate: the manifest's `pr` steps for the diff from `repo.main` or `--base`. |
| `check pr --rules` | The `rules` steps only: static checks before review. |
| `check base-red` | Runs the tests a PR adds or changes on its merge base and reports each result. |
| `check batch` | The batch gate: the `batch` steps on the whole workspace, with resumable state. |
| `check heavy` | The heavy-tier tests `check pr` leaves out, then the heavy report and the full fuzz smoke. |
| `check linux [pr\|batch]` | The PR or batch gate inside the builder image. |
| `precheck` | The `precheck` steps, one after another, stopping at the first failure. |
| `merge <pr>` | Gates one PR on its merged tree and posts the `required` status; with `--merge --subject`, merges it. |
| `merge --train` | Gates and merges an ordered list of PRs. |
| `doctor` | Checks the toolchain, the nightly, the listed tools and the container runtime. |
| `build product` | Builds the manifest's `[product]` binary for a supported target, or prints its flags. |
| `command-table` | Rewrites, or with `--check` compares, the generated command index on `paths.command_page`. |
| `bench-check` | Flags benchmark numbers in a PR body that no committed bench output backs. |
| `host-drift` | Compares two host calibration files. |
| `notices` | Regenerates, or with `--check` compares, `THIRD_PARTY_NOTICES.md`. |
| `vet-summary` | Prints the dependency count and the cargo-vet exemption count. |
| `fuzz-smoke`, `fuzz sync`, `fuzz-soak` | Fuzz inventory, the generated `fuzz/Cargo.toml` blocks, and long fuzz runs. |
| `results record`, `results fetch`, `results check` | Lists large result files in a committed manifest and keeps them in a store outside the repository; fetches and verifies them; fails a committed data file. |
| `worktree gc` | Lists, or with `--apply` removes, stale git worktrees. |
| any `[forward]` command | Runs `cargo run -p <forward.package> -- <command>`. |

`cargo xtask --help` prints the same list with full usage lines, the workspace's forwarded commands included. [docs/commands.md](docs/commands.md) has every flag, exit code and environment variable.

## Documentation

- [docs/manifest.md](docs/manifest.md): the `.config/xtask.toml` schema, key by key, with examples.
- [docs/commands.md](docs/commands.md): every command and flag, exit codes and environment variables.
- [docs/gates.md](docs/gates.md): how `check pr` and `check batch` plan and run steps, and how a merge train reuses a batch result.
- [docs/releasing.md](docs/releasing.md): cutting a release and moving a workspace's pin.
- [CHANGELOG.md](CHANGELOG.md): what changed in each release.
- `crates/xtask/AGENTS.md` and `crates/gatekit/AGENTS.md`: ownership and invariants for people who change the tool.
- `crates/xtask/testdata/fixture`: a small synthetic workspace with a complete manifest. Read its `.config/xtask.toml` as the worked example.

## Tests

```sh
cargo nextest run --workspace
cargo test --locked --doc -p xtask
```

The tests read the fixture workspace's manifest: `.cargo/config.toml` sets `XTASK_MANIFEST` to `crates/xtask/testdata/fixture/.config/xtask.toml`. They build their own git repositories in temporary directories and need no other checkout.

`no_workspace_names` (`crates/xtask/tests/it/no_workspace_names.rs`) guards the repository itself. It fails when a source, test, fixture or guide under `crates/` (or the root `Cargo.toml`, `README.md`, `clippy.toml` or `.cargo/config.toml`) names a crate or path of the workspace xtask was first built for. It holds those names only as SHA-256 digests. Files under `docs/` and `CHANGELOG.md` are outside its scan, so keep them clean by hand.

`crates/xtask/tests/it/guides.rs` holds the rules for a crate guide (`# <crate>` heading, Ownership, Invariants and Fast Verification sections in that order, an `sh` fence that names `-p <crate>`, no em or en dash). Its tests check the rules on fixtures only; no test applies them to the real `AGENTS.md` files yet.

Run one test alone with a filter:

```sh
cargo nextest run --workspace -E 'test(no_workspace_names)'
```
