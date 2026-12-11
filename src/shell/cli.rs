//! CLI execution: argument parsing, output formatting, and exit code mapping.

use std::fmt::Display;

use crate::core::cli::{CliAction, HELP, VERSION, parse};
use crate::core::render::completion_message;
use crate::core::source::OutputTarget;
use crate::shell::{ingest, write_stderr_line, write_stdout_line};

/// Executes the command-line interface entry point.
///
/// Parses arguments, renders help text or performs ingestion, formats user-facing
/// status messages, and returns the appropriate process exit code (`0` on success, `1` on error).
pub fn run_cli<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString>,
{
    let action = match parse(args) {
        Ok(action) => action,
        Err(error) => return report_error(&error),
    };

    let config = match action {
        CliAction::Help => {
            write_stdout_line(HELP);
            return 0;
        }
        CliAction::Version => {
            write_stdout_line(VERSION);
            return 0;
        }
        CliAction::Run(config) => config,
    };

    let report = match ingest(&config) {
        Ok(report) => report,
        Err(error) => return report_error(&error),
    };
    let message = completion_message(&report);
    match &report.output {
        OutputTarget::File(_) => write_stdout_line(&message),
        OutputTarget::Stdout => write_stderr_line(&message),
    }
    0
}

/// Writes one `error:` line to stderr and returns the failure exit code.
fn report_error(error: &impl Display) -> i32 {
    write_stderr_line(format_args!("error: {error}"));
    1
}
