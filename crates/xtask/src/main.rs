//! The `xtask` command line; `cargo xtask --help` lists every command from `command_table::COMMANDS`.
//! The dispatch lives in the library ([`xtask::run`]) so a workspace's shim crate can call it.

#![forbid(unsafe_code)]

fn main() -> std::process::ExitCode {
    xtask::run(std::env::args().skip(1))
}
