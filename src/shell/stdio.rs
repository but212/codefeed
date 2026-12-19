//! Standard output and error line helpers for the imperative shell.

use std::fmt::Display;
use std::io::{self, Write as _};

/// Writes one line to stdout. A closed stdout is not an error, so the failure is dropped.
pub(super) fn write_stdout_line(line: impl Display) {
    let _ = writeln!(io::stdout().lock(), "{line}");
}

/// Writes one line to stderr. A closed stderr is not an error, so the failure is dropped.
pub(super) fn write_stderr_line(line: impl Display) {
    let _ = writeln!(io::stderr().lock(), "{line}");
}
