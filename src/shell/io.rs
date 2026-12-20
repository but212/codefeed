//! Leaf I/O helpers shared across shell modules without pulling in orchestration.

use std::fmt::Display;
use std::io::{self, Read, Write as _};

/// Reads up to `max_bytes.saturating_add(1)` bytes from `reader` into `buf`.
///
/// The extra sentinel byte lets callers distinguish an exact-limit payload from an overrun without
/// reading the rest of the stream.
pub(super) fn read_capped(
    reader: impl Read,
    max_bytes: u64,
    buf: &mut Vec<u8>,
) -> io::Result<usize> {
    reader.take(max_bytes.saturating_add(1)).read_to_end(buf)
}

/// Writes one line to stdout. A closed stdout is not an error, so the failure is dropped.
pub(super) fn write_stdout_line(line: impl Display) {
    let _ = writeln!(io::stdout().lock(), "{line}");
}

/// Writes one line to stderr. A closed stderr is not an error, so the failure is dropped.
pub(super) fn write_stderr_line(line: impl Display) {
    let _ = writeln!(io::stderr().lock(), "{line}");
}
