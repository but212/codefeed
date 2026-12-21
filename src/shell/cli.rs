//! CLI execution: argument parsing, output formatting, and exit code mapping.

use std::ffi::OsString;
use std::fmt::Display;
use std::io::Write as _;

use crate::core::cli::{CliAction, HELP, VERSION, completion_message, parse};
use crate::core::config::OutputTarget;
use crate::shell::ingest;
use crate::shell::io::write_stderr_line;

/// Executes the command-line interface entry point.
///
/// Parses arguments, renders help text or performs ingestion, formats user-facing
/// status messages, and returns the appropriate process exit code (`0` on success, `1` on error).
pub fn run_cli<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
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
    let message = completion_message(&report, &config.output);
    match &config.output {
        OutputTarget::File(_) => write_stdout_line(&message),
        OutputTarget::Stdout => write_stderr_line(&message),
    }
    0
}

/// Writes one line to stdout. A closed stdout is not an error, so the failure is dropped.
fn write_stdout_line(line: impl Display) {
    let _ = writeln!(std::io::stdout().lock(), "{line}");
}

/// Writes one `error:` line to stderr and returns the failure exit code.
fn report_error(error: &impl Display) -> i32 {
    write_stderr_line(format_args!("error: {error}"));
    1
}
