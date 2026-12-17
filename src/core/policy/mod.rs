//! Single source of truth for ingestion policies, limits, and conventions.

use memchr::memrchr;

mod exclude;

pub use exclude::ExcludePatterns;
pub(crate) use exclude::compile_gitignore;

/// Environment variables holding the GitHub token, in lookup order. The first non-empty value wins.
pub(crate) const GITHUB_TOKEN_ENV_VARS: [&str; 2] = ["GITHUB_TOKEN", "GH_TOKEN"];
/// Environment variables holding the GitLab token, in lookup order. The first non-empty value wins.
pub(crate) const GITLAB_TOKEN_ENV_VARS: [&str; 2] = ["GITLAB_TOKEN", "GL_TOKEN"];

/// Known sensitive file extensions (case-insensitive) excluded prior to reading or download.
///
/// Note: `credentials` is matched as an extension here (`*.credentials`, e.g., `aws.credentials`),
/// and is also matched as a filename prefix in [`SENSITIVE_PREFIXES`] (`credentials*`, e.g., `credentials.json`).
const SENSITIVE_EXTENSIONS: &[&str] = &["pem", "key", "p12", "pkcs12", "pfx", "credentials"];

/// Known sensitive filename prefixes (case-insensitive) excluded prior to reading or download.
const SENSITIVE_PREFIXES: &[&str] = &[
    ".env",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    "credentials",
];

/// Returns `true` if `file_name` matches a sensitive credentials pattern (T1).
#[must_use]
pub(crate) fn is_ignored_filename(file_name: &[u8]) -> bool {
    let has_sensitive_prefix = SENSITIVE_PREFIXES.iter().any(|&prefix| {
        let p_bytes = prefix.as_bytes();
        file_name.len() >= p_bytes.len() && file_name[..p_bytes.len()].eq_ignore_ascii_case(p_bytes)
    });
    if has_sensitive_prefix {
        return true;
    }

    let Some(dot_idx) = memrchr(b'.', file_name) else {
        return false;
    };

    let extension = &file_name[dot_idx + 1..];
    SENSITIVE_EXTENSIONS
        .iter()
        .any(|&target| extension.eq_ignore_ascii_case(target.as_bytes()))
}

/// Maximum individual file size accepted. Larger files are skipped.
pub(crate) const MAX_FILE_SIZE: u64 = 1024 * 1024;
/// Companion `usize` constant for [`MAX_FILE_SIZE`] used in tests.
#[cfg(test)]
#[expect(
    clippy::cast_possible_truncation,
    reason = "MAX_FILE_SIZE fits in usize on all supported targets"
)]
pub(crate) const MAX_FILE_SIZE_USIZE: usize = MAX_FILE_SIZE as usize;
/// Maximum rendered digest size. Overflows return [`DomainError::OutputTooLarge`](crate::core::error::DomainError::OutputTooLarge).
pub(crate) const MAX_OUTPUT_SIZE: u64 = 20 * 1024 * 1024;
/// Companion `usize` constant for [`MAX_OUTPUT_SIZE`] used in buffer allocations and tests.
#[cfg(test)]
#[expect(
    clippy::cast_possible_truncation,
    reason = "MAX_OUTPUT_SIZE fits in usize on all supported targets"
)]
pub(crate) const MAX_OUTPUT_SIZE_USIZE: usize = MAX_OUTPUT_SIZE as usize;
/// Maximum candidate files evaluated before candidate budget overflows.
pub(crate) const MAX_FILE_COUNT: usize = 10_000;
/// Largest files listed by the `MAX_OUTPUT_SIZE` overflow diagnostic.
pub(crate) const OVERFLOW_LARGEST_FILES: usize = 5;
/// Largest directories listed by the `MAX_FILE_COUNT` overflow diagnostic.
pub(crate) const OVERFLOW_LARGEST_DIRECTORIES: usize = 3;
/// Maximum directory nesting depth for local descent and classified archive files.
pub(crate) const MAX_PATH_DEPTH: usize = 256;
/// Maximum allowable path length in bytes. Paths exceeding this limit are skipped.
pub(crate) const MAX_PATH_BYTES: usize = 4096;
/// Maximum entries one local directory may list, hidden and ignored ones included. Overflow fails the run.
pub(crate) const MAX_DIR_ENTRIES: usize = 20_000;
/// Maximum decompressed archive stream length, entry bodies included. Overflow fails the run.
pub(crate) const ARCHIVE_MAX_DECOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;
/// Capacity in bytes for buffering incoming archive decompression streams.
pub(crate) const ARCHIVE_BUFFER_BYTES: usize = 64 * 1024;
/// Bytes one tar entry-header read may consume from the decompressed archive stream. Covers the
/// previous entry's padding plus the GNU `L`/`K` and PAX `x` extension bodies and the header itself.
pub(crate) const ARCHIVE_MAX_HEADER_BYTES: u64 = 64 * 1024;
/// Bytes of a PAX global header read for its `comment=<sha>` revision record.
pub(crate) const ARCHIVE_PAX_GLOBAL_BYTES: u64 = 1024;
/// Bytes of a non-success remote API response body kept for the error message.
pub(crate) const REMOTE_ERROR_BODY_BYTES: u64 = 4 * 1024;
/// Capacity in messages of each local pipeline channel (jobs and slots). A full channel blocks its
/// sender, which bounds the file bodies held at once to this value plus two.
pub(crate) const LOCAL_CHANNEL_CAPACITY: usize = 64;
/// Maximum local read workers. Fewer available cores use fewer workers.
pub(crate) const MAX_LOCAL_WORKERS: usize = 12;

/// Maximum duration in seconds allowed for whole-archive Tarball transfer.
pub(crate) const ARCHIVE_MAX_SECS: u64 = 300;
/// Maximum total HTTP request attempts.
pub(crate) const MAX_ATTEMPTS: usize = 3;
/// Fast byte-level token heuristic constant for English text and source code.
pub(crate) const ASCII_BYTES_PER_TOKEN: usize = 4;
/// Base initial delay in milliseconds for exponential backoff.
pub(crate) const RETRY_INITIAL_DELAY_MS: u64 = 250;
/// Maximum delay cap in milliseconds for exponential backoff.
pub(crate) const RETRY_MAX_DELAY_MS: u64 = 5_000;
/// HTTP response headers timeout in seconds for remote API requests.
pub(crate) const REMOTE_TIMEOUT_SECS: u64 = 30;

#[expect(
    clippy::cast_possible_truncation,
    reason = "compile-time assertion specifically verifies that these limits fit in usize without truncation"
)]
const _: () = {
    assert!(MAX_FILE_SIZE <= MAX_OUTPUT_SIZE);
    assert!(MAX_FILE_COUNT > 0);
    assert!(MAX_PATH_DEPTH > 0);
    assert!(OVERFLOW_LARGEST_FILES > 0);
    assert!(OVERFLOW_LARGEST_DIRECTORIES > 0);
    assert!(ASCII_BYTES_PER_TOKEN > 0);
    assert!(MAX_ATTEMPTS > 0);
    assert!(REMOTE_TIMEOUT_SECS <= ARCHIVE_MAX_SECS);
    assert!(ARCHIVE_BUFFER_BYTES > 0);
    // Padding (511) + three extension bodies, each a header block plus a full-length path, + final header.
    assert!(ARCHIVE_MAX_HEADER_BYTES >= 511 + 3 * (512 + MAX_PATH_BYTES as u64 + 1024) + 512);
    // One maximal record `NN comment=<64 hex>\n` (`parse_pax_comment` accepts 64-hex SHAs).
    assert!(ARCHIVE_PAX_GLOBAL_BYTES >= ("NN comment=".len() + 64 + 1) as u64);
    assert!(MAX_DIR_ENTRIES > 0);
    assert!(ARCHIVE_MAX_DECOMPRESSED_BYTES >= MAX_OUTPUT_SIZE);
    assert!(LOCAL_CHANNEL_CAPACITY > 0);
    assert!(MAX_LOCAL_WORKERS > 0);
    assert!(MAX_FILE_SIZE as usize as u64 == MAX_FILE_SIZE);
    assert!(MAX_OUTPUT_SIZE as usize as u64 == MAX_OUTPUT_SIZE);
    assert!(ARCHIVE_MAX_HEADER_BYTES as usize as u64 == ARCHIVE_MAX_HEADER_BYTES);
};

/// Configurable finite resource limits for repository ingestion (T2).
///
/// Construct via [`Default::default`] or struct update syntax (`Limits { ..Limits::default() }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Maximum individual file size accepted in bytes. Larger files are skipped.
    pub max_file_size: u64,
    /// Maximum rendered digest size in bytes.
    pub max_output_size: u64,
    /// Maximum candidate files evaluated before candidate budget overflows.
    pub max_file_count: usize,
    /// Maximum directory nesting depth.
    pub max_path_depth: usize,
    /// Maximum entries one local directory may list, hidden and ignored ones included.
    pub max_dir_entries: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_file_size: MAX_FILE_SIZE,
            max_output_size: MAX_OUTPUT_SIZE,
            max_file_count: MAX_FILE_COUNT,
            max_path_depth: MAX_PATH_DEPTH,
            max_dir_entries: MAX_DIR_ENTRIES,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_ignored_filename_applies_each_rule() {
        // Sensitive prefixes match the start of the name, ignoring ASCII case.
        for prefix in SENSITIVE_PREFIXES {
            for name in [
                (*prefix).to_string(),
                prefix.to_ascii_uppercase(),
                format!("{prefix}.pub"),
            ] {
                assert!(is_ignored_filename(name.as_bytes()), "{name}");
            }
            assert!(
                !is_ignored_filename(format!("x{prefix}").as_bytes()),
                "x{prefix}"
            );
        }
        // Sensitive extensions match after the final dot, ignoring ASCII case.
        for ext in SENSITIVE_EXTENSIONS {
            for name in [
                format!("x.{ext}"),
                format!("X.{}", ext.to_ascii_uppercase()),
            ] {
                assert!(is_ignored_filename(name.as_bytes()), "{name}");
            }
            assert!(
                !is_ignored_filename(format!("x.{ext}s").as_bytes()),
                "x.{ext}s"
            );
        }
        for name in ["Cargo.toml", "main.rs", "Makefile", "environment.rs"] {
            assert!(!is_ignored_filename(name.as_bytes()), "{name}");
        }
    }

    #[test]
    fn limits_allows_orthogonal_and_zero_bounds() {
        let zeroed = Limits {
            max_file_size: 0,
            max_output_size: 0,
            max_file_count: 0,
            max_path_depth: 0,
            max_dir_entries: 0,
        };
        assert_eq!(zeroed.max_file_size, 0);
        assert_eq!(zeroed.max_output_size, 0);
        assert_eq!(zeroed.max_file_count, 0);
        assert_eq!(zeroed.max_path_depth, 0);
        assert_eq!(zeroed.max_dir_entries, 0);

        let orthogonal = Limits {
            max_file_size: u64::MAX,
            max_output_size: 100,
            ..Limits::default()
        };
        assert_eq!(orthogonal.max_file_size, u64::MAX);
        assert_eq!(orthogonal.max_output_size, 100);
    }
}
