//! cortadisd-dev: the same daemon as `cortadisd`, built with `--features dev`
//! for the development environment (cortadis.dev). See `flavor` in the
//! protocol crate for everything that differs.

#[path = "../main.rs"]
mod daemon_main;

fn main() -> std::process::ExitCode {
    daemon_main::main()
}
