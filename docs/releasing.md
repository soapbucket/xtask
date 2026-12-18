# Releasing xtask and moving a pin

A workspace runs the xtask build of one git tag. A release is a tag on `main` plus a `CHANGELOG.md` entry. Nothing is published to crates.io: both crates have `publish = false` (`Cargo.toml`, `[workspace.package]`).

## Versions

Tags are `vX.Y.Z`. The crate versions in `crates/xtask/Cargo.toml` and `crates/gatekit/Cargo.toml` read `0.0.0` today, including at `v0.1.0`; the tag is the only version a user sees. From the next release on, set both crate versions to the tag's number so `cargo install --list` and the tag agree.

Pick the number from what a workspace has to change to move its pin:

- **Major**: the manifest schema changes (`SCHEMA` in `crates/xtask/src/config.rs`), or a command, flag, exit code or output line that scripts read changes meaning. A schema bump makes the new build refuse every old manifest with `schema = 1 is not supported`, so a workspace must update `.config/xtask.toml` in the same change that moves its pin.
- **Minor**: a new command, flag, manifest key, role or step behavior that an old manifest does not need to mention.
- **Patch**: fixes that keep every command, key and output line as it was.

While the major version is 0, treat a minor bump as the breaking one and say so in the changelog.

## Cutting a release

1. Start from a clean, up-to-date `main`.
2. Move the `Unreleased` entries in `CHANGELOG.md` under a new `## vX.Y.Z (YYYY-MM-DD)` heading. Name every manifest change and every changed command, flag or exit code.
3. Set `version = "X.Y.Z"` in `crates/xtask/Cargo.toml` and `crates/gatekit/Cargo.toml`, then refresh the lock file. Users install with `--locked`, so the committed `Cargo.lock` must match:

   ```sh
   cargo update --workspace
   git diff Cargo.lock    # only the two version lines should change
   ```

4. Run the checks:

   ```sh
   cargo fmt --all --check
   cargo clippy --workspace --all-targets --locked -- -D warnings
   cargo nextest run --workspace --locked
   cargo test --locked --doc -p xtask
   ```

5. Commit the changelog, the two manifests and `Cargo.lock` as one commit, for example `Release vX.Y.Z`, and merge it to `main`.
6. Tag that commit with an annotated tag and push the tag:

   ```sh
   git tag -a vX.Y.Z -m "xtask vX.Y.Z: <one line from the changelog>"
   git push origin vX.Y.Z
   ```

7. Check that the tag installs from a clean directory:

   ```sh
   cargo install --git https://github.com/OWNER/xtask --tag vX.Y.Z --locked --force xtask
   cargo install --list | grep -A1 '^xtask '
   ```

   The list shows the source URL with `?tag=vX.Y.Z` and the commit.

Never move or delete a pushed tag. A workspace that pinned it must get the same build every time. Fix a bad release with a new patch release.

## Moving a workspace's pin

1. Read `CHANGELOG.md` from the old tag to the new one. Note any manifest, flag or exit code change.
2. Install the new tag on your machine:

   ```sh
   cargo install --git https://github.com/OWNER/xtask --tag vX.Y.Z --locked --force xtask
   ln -sf xtask ~/.cargo/bin/cargo-xtask
   ```

3. In the workspace, change the recorded tag (wherever the workspace keeps it: a pin file, its setup script, its docs) and apply any manifest changes the changelog names.
4. Run the new build against the workspace:

   ```sh
   cargo xtask doctor                 # loads and checks .config/xtask.toml first
   cargo xtask check pr --rules
   cargo xtask check pr --all
   ```

   A manifest the new build cannot read fails with exit 2 and an `xtask: .config/xtask.toml: ...` message. `--help` is no test of this: it ignores a manifest that does not load.
5. Open one PR with the pin change and the manifest change together.
6. Every machine that runs the gate (developer machines, remote gate hosts, the builder image `check linux` uses) installs from the recorded tag. Update them when the PR merges, or the old build keeps gating with the new manifest.

To go back, record the previous tag and reinstall it the same way.
