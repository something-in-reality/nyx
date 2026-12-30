//! Sets up a sandbox for the builder of a derivation, and runs the builder in it.

use std::process::ExitCode;

fn main() -> ExitCode {
    build::sandbox_main()
}
