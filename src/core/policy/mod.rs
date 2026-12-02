//! Single source of truth for ingestion policies, limits, and conventions.

use memchr::memrchr;

mod exclude;

pub use exclude::ExcludePatterns;
pub(crate) use exclude::compile_gitignore;

/// Environment variables holding the GitHub token, in lookup order. The first non-empty value wins.
pub(crate) const TOKEN_ENV_VARS: [&str; 2] = ["GITHUB_TOKEN", "GH_TOKEN"];

/// Conventional lockfiles excluded before candidate budget accounting.
const NOISE: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lock",
    "bun.lockb",
    "go.sum",
    "poetry.lock",
    "Pipfile.lock",
    "composer.lock",
    "Gemfile.lock",
];

/// Known sensitive file extensions (case-insensitive) excluded prior to reading or download.
///
/// Note: `credentials` is matched as an extension here (`*.credentials`, e.g., `aws.credentials`),
/// and is also matched as a filename prefix in [`SENSITIVE_PREFIXES`] (`credentials*`, e.g., `credentials.json`).
const SENSITIVE_EXTENSIONS: &[&str] = &["pem", "key", "p12", "pkcs12", "pfx", "credentials"];

/// Known sensitive filename prefixes (case-insensitive) excluded prior to reading or download.
const SENSITIVE_PREFIXES: &[&str] = &["id_rsa", "id_ed25519", "id_ecdsa", "id_dsa", "credentials"];

/// Returns `true` if raw path segment bytes start with a dot (`.`), marking a hidden file or directory.
#[must_use]
pub(crate) const fn is_hidden_segment(segment: &[u8]) -> bool {
    matches!(segment, [b'.', ..])
}

/// Returns `true` if `file_name` matches a known noise file or a sensitive credentials pattern.
#[must_use]
pub(crate) fn is_ignored_filename(file_name: &[u8]) -> bool {
    let is_noise = NOISE.iter().any(|&noise| noise.as_bytes() == file_name);
    if is_noise {
        return true;
    }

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
/// Companion `usize` constant for [`MAX_FILE_SIZE`] used in buffer allocations and tests.
#[expect(
    clippy::cast_possible_truncation,
    reason = "MAX_FILE_SIZE fits in usize on all supported targets"
)]
pub(crate) const MAX_FILE_SIZE_USIZE: usize = MAX_FILE_SIZE as usize;
/// Maximum rendered digest size. Overflows return [`DomainError::OutputTooLarge`](crate::core::error::DomainError::OutputTooLarge).
pub(crate) const MAX_OUTPUT_SIZE: u64 = 20 * 1024 * 1024;
/// Companion `usize` constant for [`MAX_OUTPUT_SIZE`] used in buffer allocations and tests.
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
/// Bytes of a non-success GitHub API response body kept for the error message.
pub(crate) const GITHUB_ERROR_BODY_BYTES: u64 = 4 * 1024;
/// Capacity in messages of each local pipeline channel (jobs and slots). A full channel blocks its
/// sender, which bounds the file bodies held at once to this value plus two (security §5, §8).
pub(crate) const LOCAL_CHANNEL_CAPACITY: usize = 64;
/// Maximum local read workers. Fewer available cores use fewer workers (security §8).
pub(crate) const MAX_LOCAL_WORKERS: usize = 12;

/// Maximum duration in seconds allowed for whole-archive Tarball transfer.
pub(crate) const ARCHIVE_MAX_SECS: u64 = 300;
/// Maximum GitHub owner name length in bytes.
pub(crate) const GITHUB_OWNER_MAX_LEN: usize = 39;
/// Allowed length of a GitHub Enterprise Managed User shortcode in bytes.
pub(crate) const GITHUB_MANAGED_SHORTCODE_LEN: std::ops::RangeInclusive<usize> = 3..=8;
/// Maximum GitHub repository name length in bytes.
pub(crate) const GITHUB_NAME_MAX_LEN: usize = 100;
/// Maximum total HTTP request attempts.
pub(crate) const MAX_ATTEMPTS: usize = 3;
/// Fast byte-level token heuristic constant for English text and source code.
pub(crate) const ASCII_BYTES_PER_TOKEN: usize = 4;
/// Base initial delay in milliseconds for exponential backoff.
pub(crate) const RETRY_INITIAL_DELAY_MS: u64 = 250;
/// Maximum delay cap in milliseconds for exponential backoff.
pub(crate) const RETRY_MAX_DELAY_MS: u64 = 5_000;
/// HTTP response headers timeout in seconds for GitHub API requests.
pub(crate) const GITHUB_TIMEOUT_SECS: u64 = 30;

#[expect(
    clippy::cast_possible_truncation,
    reason = "compile-time assertion specifically verifies that these limits fit in usize without truncation"
)]
const _: () = {
    assert!(MAX_OUTPUT_SIZE + MAX_FILE_SIZE + MAX_PATH_BYTES as u64 <= u32::MAX as u64);
    assert!((MAX_FILE_COUNT as u64) * (MAX_PATH_BYTES as u64) <= u32::MAX as u64);
    assert!(MAX_FILE_COUNT < u32::MAX as usize);
    assert!(MAX_FILE_SIZE <= MAX_OUTPUT_SIZE);
    assert!(MAX_PATH_BYTES as u64 <= MAX_FILE_SIZE);
    assert!(MAX_FILE_COUNT > 0);
    assert!(MAX_PATH_DEPTH > 0);
    assert!(OVERFLOW_LARGEST_FILES > 0);
    assert!(OVERFLOW_LARGEST_DIRECTORIES > 0);
    assert!(ASCII_BYTES_PER_TOKEN > 0);
    assert!(GITHUB_TIMEOUT_SECS <= ARCHIVE_MAX_SECS);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const SPEC: &str = include_str!("../../../docs/security_and_filtering.md");

    /// Text between two headings of the specification.
    fn section(from: &str, to: &str) -> &'static str {
        let rest = &SPEC[SPEC.find(from).expect("heading exists")..];
        &rest[..rest.find(to).expect("next heading exists")]
    }

    /// The code spans of `text`, sorted.
    fn code_spans(text: &str) -> Vec<&str> {
        let mut spans: Vec<&str> = text.split('`').skip(1).step_by(2).collect();
        spans.sort_unstable();
        spans
    }

    /// The code spans of the list that follows `label` on its bullet, up to the first `. Matches`.
    fn bullet_list(section: &'static str, label: &str) -> Vec<&'static str> {
        let line = section
            .lines()
            .find(|line| line.starts_with(label))
            .expect("bullet exists");
        let list = line.split_once(":** ").expect("bullet has a list").1;
        code_spans(list.split(". Matches").next().expect("split yields a part"))
    }

    fn sorted(list: &[&'static str]) -> Vec<&'static str> {
        let mut list = list.to_vec();
        list.sort_unstable();
        list
    }

    #[test]
    fn lists_match_security_specification() {
        let mut noise: Vec<&str> = section("### 3.2", "### 3.3")
            .lines()
            .filter(|line| line.starts_with("| `"))
            .flat_map(code_spans)
            .collect();
        noise.sort_unstable();
        assert_eq!(noise, sorted(NOISE), "§ 3.2 noise lockfiles");

        let sensitive = section("### 3.3", "### 3.4");
        assert_eq!(
            bullet_list(sensitive, "- **Prefixes"),
            sorted(SENSITIVE_PREFIXES),
            "§ 3.3 prefixes"
        );
        assert_eq!(
            bullet_list(sensitive, "- **Extensions"),
            sorted(SENSITIVE_EXTENSIONS),
            "§ 3.3 extensions"
        );
    }

    #[test]
    fn is_ignored_filename_applies_each_rule() {
        // Noise names match the whole final segment, case-sensitively.
        for name in NOISE {
            assert!(is_ignored_filename(name.as_bytes()), "{name}");
            assert!(
                !is_ignored_filename(name.to_ascii_uppercase().as_bytes()),
                "{name}"
            );
            assert!(
                !is_ignored_filename(format!("{name}.orig").as_bytes()),
                "{name}"
            );
        }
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
    fn is_hidden_segment_is_leading_dot() {
        assert!(is_hidden_segment(b".git"));
        assert!(is_hidden_segment(b".env"));
        assert!(is_hidden_segment(b"."));
        assert!(is_hidden_segment(b".."));
        assert!(!is_hidden_segment(b"src"));
        assert!(!is_hidden_segment(b""));
        assert!(!is_hidden_segment(b"file.txt"));
    }

    fn format_with_commas(mut n: u64) -> String {
        if n == 0 {
            return "0".to_string();
        }
        let mut parts = Vec::new();
        while n > 0 {
            let rem = n % 1000;
            n /= 1000;
            if n > 0 {
                parts.push(format!("{rem:03}"));
            } else {
                parts.push(format!("{rem}"));
            }
        }
        parts.reverse();
        parts.join(",")
    }

    fn parse_limits_table(spec: &str) -> HashMap<&str, &str> {
        let sec8_start = spec
            .split("## 8. Limit Values")
            .nth(1)
            .expect("security_and_filtering.md must contain '## 8. Limit Values'");
        let sec8_body = sec8_start.split("\n## ").next().unwrap_or(sec8_start);

        let mut table = HashMap::new();
        for line in sec8_body.lines().filter(|line| line.starts_with("| `")) {
            let cols: Vec<&str> = line.split('|').map(str::trim).collect();
            assert!(
                cols.len() >= 4,
                "table row does not have at least 4 pipe-delimited columns: {line}"
            );
            let constant = cols[1].trim_matches('`');
            let value = cols[2];
            let previous = table.insert(constant, value);
            assert!(
                previous.is_none(),
                "duplicate constant row detected in table: {constant}"
            );
        }
        table
    }

    #[test]
    fn limit_constants_match_security_specification_table() {
        let table = parse_limits_table(SPEC);

        let expected = [
            (
                "MAX_FILE_SIZE",
                format!("{} MiB", MAX_FILE_SIZE / (1024 * 1024)),
            ),
            (
                "MAX_PATH_BYTES",
                format!("{} B", format_with_commas(MAX_PATH_BYTES as u64)),
            ),
            ("MAX_PATH_DEPTH", format!("{MAX_PATH_DEPTH} levels")),
            (
                "MAX_FILE_COUNT",
                format!("{} files", format_with_commas(MAX_FILE_COUNT as u64)),
            ),
            (
                "MAX_OUTPUT_SIZE",
                format!("{} MiB", MAX_OUTPUT_SIZE / (1024 * 1024)),
            ),
            (
                "ARCHIVE_BUFFER_BYTES",
                format!("{} KiB", ARCHIVE_BUFFER_BYTES / 1024),
            ),
            (
                "ARCHIVE_MAX_HEADER_BYTES",
                format!("{} KiB", ARCHIVE_MAX_HEADER_BYTES / 1024),
            ),
            (
                "ARCHIVE_MAX_DECOMPRESSED_BYTES",
                format!("{} MiB", ARCHIVE_MAX_DECOMPRESSED_BYTES / (1024 * 1024)),
            ),
            (
                "MAX_DIR_ENTRIES",
                format!("{} entries", format_with_commas(MAX_DIR_ENTRIES as u64)),
            ),
            (
                "ARCHIVE_PAX_GLOBAL_BYTES",
                format!("{} KiB", ARCHIVE_PAX_GLOBAL_BYTES / 1024),
            ),
            (
                "GITHUB_ERROR_BODY_BYTES",
                format!("{} KiB", GITHUB_ERROR_BODY_BYTES / 1024),
            ),
            (
                "LOCAL_CHANNEL_CAPACITY",
                format!("{LOCAL_CHANNEL_CAPACITY} messages"),
            ),
            ("MAX_LOCAL_WORKERS", format!("{MAX_LOCAL_WORKERS} threads")),
            ("ARCHIVE_MAX_SECS", format!("{ARCHIVE_MAX_SECS} s")),
            ("GITHUB_TIMEOUT_SECS", format!("{GITHUB_TIMEOUT_SECS} s")),
            ("GITHUB_OWNER_MAX_LEN", format!("{GITHUB_OWNER_MAX_LEN} B")),
            (
                "GITHUB_MANAGED_SHORTCODE_LEN",
                format!(
                    "{}-{} B",
                    GITHUB_MANAGED_SHORTCODE_LEN.start(),
                    GITHUB_MANAGED_SHORTCODE_LEN.end()
                ),
            ),
            ("GITHUB_NAME_MAX_LEN", format!("{GITHUB_NAME_MAX_LEN} B")),
            ("MAX_ATTEMPTS", format!("{MAX_ATTEMPTS} attempts")),
            (
                "RETRY_INITIAL_DELAY_MS",
                format!("{RETRY_INITIAL_DELAY_MS} ms"),
            ),
            (
                "RETRY_MAX_DELAY_MS",
                format!("{} ms", format_with_commas(RETRY_MAX_DELAY_MS)),
            ),
            (
                "ASCII_BYTES_PER_TOKEN",
                format!("{ASCII_BYTES_PER_TOKEN} B"),
            ),
            (
                "OVERFLOW_LARGEST_FILES",
                format!("{OVERFLOW_LARGEST_FILES} files"),
            ),
            (
                "OVERFLOW_LARGEST_DIRECTORIES",
                format!("{OVERFLOW_LARGEST_DIRECTORIES} directories"),
            ),
        ];

        assert_eq!(
            table.len(),
            expected.len(),
            "number of rows in sec 8 table must match the number of expected constants"
        );

        for (constant_name, expected_value) in &expected {
            let actual_value = table.get(constant_name).unwrap_or_else(|| {
                panic!("security §8 table missing entry for {constant_name}");
            });
            assert_eq!(
                *actual_value, expected_value,
                "mismatch for {constant_name}: code has {expected_value}, but docs §8 has {actual_value}"
            );
        }
    }
}
