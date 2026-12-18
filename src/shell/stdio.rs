//! Standard error diagnostic output for the imperative shell.

use std::fmt::Display;
use std::io::{self, Write as _};

/// Writes one line to stderr. A closed stderr is not an error, so the failure is dropped.
pub(super) fn write_stderr_line(line: impl Display) {
    let _ = writeln!(io::stderr().lock(), "{line}");
}
