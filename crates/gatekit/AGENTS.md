# gatekit

## Ownership

- Owns the generic readers xtask shares with workspace tests: `find_root`, `read`, the TOML error helpers, `tempdir`, `libtest`, `civil`, `container_common`, `host_calibration` and `fuzz_inventory`.
- `fuzz_inventory` reads the directories whose private decoders count from `[fuzz] delegated` in the workspace's `.config/xtask.toml`.

## Invariants

- Depends on no workspace crate and names none.
- Keep `#![forbid(unsafe_code)]` and inherit workspace lints. Use item-level lint expectations with reasons.
- Keep xtask's re-exports when moving shared APIs used by gate callers.

## Fast Verification

```sh
cargo nextest run --locked -p gatekit -p xtask
```
