//! Ingestion run configuration, output target, format, and summary report DTOs.

use std::ffi::OsStr;
use std::path::{self, Path, PathBuf};

use crate::core::error::DomainError;
use crate::core::policy::{ExcludePatterns, Limits};
use crate::core::source::{Source, Subpath};

/// Where the digest is delivered. Distinguishes a filesystem path from the
/// standard output stream at the type level; there is no sentinel path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputTarget {
    /// Writes the digest atomically to a filesystem path.
    File(PathBuf),
    /// Writes the digest directly to standard output without file creation.
    Stdout,
}

/// Extracts the terminal filename for [`OutputTarget::File`], rejecting directory-suffixed paths
/// (`out/`, `out/.`) or paths without a filename component.
pub(crate) fn output_file_name(path: &Path) -> Result<&OsStr, DomainError> {
    // `Path::file_name()` strips trailing separators and `.`, so check raw bytes first.
    let bytes = path.as_os_str().as_encoded_bytes();
    let trimmed = bytes
        .strip_suffix(b".")
        .filter(|prefix| {
            prefix
                .last()
                .is_some_and(|&b| path::is_separator(char::from(b)))
        })
        .unwrap_or(bytes);
    let has_dir_syntax = trimmed
        .last()
        .is_some_and(|&b| path::is_separator(char::from(b)));

    (!has_dir_syntax)
        .then(|| path.file_name())
        .flatten()
        .ok_or_else(|| DomainError::usage("output path has no filename"))
}

/// Output serialization format for the LLM digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DigestFormat {
    /// Delimiter-separated plain text format (default).
    #[default]
    Text,
    /// Anthropic and LLM-optimized XML structured format.
    Xml,
}

/// Execution configuration unifying source, output destination, format, exclusions, and limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunConfig {
    /// Ingestion source location.
    pub source: Source,
    /// Target destination for the rendered digest.
    pub output: OutputTarget,
    /// Serialization format for the digest.
    pub format: DigestFormat,
    /// User exclusion patterns, applied on top of the source's own `.gitignore` rules.
    pub exclude: ExcludePatterns,
    /// Resource limits enforced during collection and rendering.
    pub limits: Limits,
    /// Optional relative subdirectory scope (`--path`).
    pub subpath: Option<Subpath>,
}

impl RunConfig {
    /// Creates a new `RunConfig` with the given source, output target, and format, no user
    /// exclusions, default resource limits, and no subpath scope.
    #[must_use]
    pub fn new(source: Source, output: OutputTarget, format: DigestFormat) -> Self {
        Self {
            source,
            output,
            format,
            exclude: ExcludePatterns::default(),
            limits: Limits::default(),
            subpath: None,
        }
    }
}

/// Summary report emitted upon successful digest generation.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IngestReport {
    /// Output destination as requested in [`RunConfig`], not the canonical path the digest was written to.
    pub output: OutputTarget,
    /// Number of candidate files included in the rendered digest.
    pub included_files: usize,
    /// Number of candidate files skipped: over a size or path limit, non-UTF-8 path, unavailable, binary, or invalid UTF-8.
    pub skipped_files: usize,
    /// Approximate token count of the rendered digest.
    pub estimated_tokens: usize,
}
