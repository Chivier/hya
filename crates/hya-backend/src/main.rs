//! `hya` binary entry point. The CLI lives in the `hya_backend` library so the
//! release build optimizes it in parallel with the workspace crates instead of
//! after them, ahead of the final whole-program LTO.

use std::process::{ExitCode, Termination as _};

mod confine;

fn main() -> ExitCode {
    use hya_builtins::tools::tool_owner;
    tool_owner::maybe_run_watchdog();
    confine::maybe_run();
    tool_owner::enable();
    hya_backend::cli_main().report()
}
