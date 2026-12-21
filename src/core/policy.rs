//! Single source of truth for ingestion policies, limits, user exclusions (`--exclude`), and `.gitignore` rule compilation.

use std::path::Path;
use std::str;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use memchr::memrchr;

use crate::core::error::{DomainError, ErrorDetail};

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
pub(crate) fn is_sensitive_filename(file_name: &[u8]) -> bool {
    let has_sensitive_prefix = SENSITIVE_PREFIXES.iter().any(|&prefix| {
        let prefix_bytes = prefix.as_bytes();
        file_name
            .get(..prefix_bytes.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix_bytes))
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
/// Companion `usize` constant for [`MAX_OUTPUT_SIZE`] used in tests.
#[cfg(test)]
#[expect(
    clippy::cast_possible_truncation,
    reason = "MAX_OUTPUT_SIZE fits in usize on all supported targets"
)]
pub(crate) const MAX_OUTPUT_SIZE_USIZE: usize = MAX_OUTPUT_SIZE as usize;
/// Maximum candidate files evaluated before candidate budget overflows.
pub(crate) const MAX_FILE_COUNT: usize = 10_000;
/// Maximum directory nesting depth for local descent and classified archive files.
pub(crate) const MAX_PATH_DEPTH: usize = 256;
/// Maximum allowable path length in bytes. Paths exceeding this limit are skipped.
pub(crate) const MAX_PATH_BYTES: usize = 4096;
/// Maximum entries one local directory may list, hidden and ignored ones included. Overflow fails the run.
pub(crate) const MAX_DIR_ENTRIES: usize = 20_000;
/// Maximum decompressed archive stream length, entry bodies included. Overflow fails the run.
pub(crate) const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
/// Bytes one tar entry-header read may consume from the decompressed archive stream. Covers the
/// previous entry's padding plus the GNU `L`/`K` and PAX `x` extension bodies and the header itself.
pub(crate) const MAX_ARCHIVE_HEADER_BYTES: u64 = 64 * 1024;
#[expect(
    clippy::cast_possible_truncation,
    reason = "compile-time assertion specifically verifies that these limits fit in usize without truncation"
)]
const _: () = {
    // Genuine domain invariants only: every limit is positive, the header-read budget cannot
    // exceed the whole-stream budget, and each `u64` limit is representable in `usize`. Independent
    // bounds are deliberately not coupled (e.g. no `MAX_FILE_SIZE <= MAX_OUTPUT_SIZE` or
    // `MAX_ARCHIVE_BYTES >= MAX_OUTPUT_SIZE`).
    assert!(MAX_FILE_SIZE > 0);
    assert!(MAX_OUTPUT_SIZE > 0);
    assert!(MAX_FILE_COUNT > 0);
    assert!(MAX_PATH_DEPTH > 0);
    assert!(MAX_PATH_BYTES > 0);
    assert!(MAX_DIR_ENTRIES > 0);
    assert!(MAX_ARCHIVE_BYTES > 0);
    assert!(MAX_ARCHIVE_HEADER_BYTES > 0);
    assert!(MAX_ARCHIVE_HEADER_BYTES <= MAX_ARCHIVE_BYTES);
    assert!(MAX_FILE_SIZE as usize as u64 == MAX_FILE_SIZE);
    assert!(MAX_OUTPUT_SIZE as usize as u64 == MAX_OUTPUT_SIZE);
    assert!(MAX_ARCHIVE_BYTES as usize as u64 == MAX_ARCHIVE_BYTES);
    assert!(MAX_ARCHIVE_HEADER_BYTES as usize as u64 == MAX_ARCHIVE_HEADER_BYTES);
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

/// Conventional lockfiles excluded by default unless re-included via `--exclude '!<name>'`.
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

/// Validated user exclusion patterns, matched with `.gitignore` semantics.
///
/// Patterns are relative to the source root and case-sensitive. They are independent of the source's
/// own `.gitignore` files: a path is excluded when either source drops it.
#[derive(Clone, Debug)]
pub struct ExcludePatterns {
    patterns: Vec<String>,
    rules: Gitignore,
}

impl Default for ExcludePatterns {
    fn default() -> Self {
        compile_patterns(Vec::new()).expect("default exclusion literals compile")
    }
}

/// Compares normalized user pattern lists in order (syntactic, not semantic equivalence).
impl PartialEq for ExcludePatterns {
    fn eq(&self, other: &Self) -> bool {
        self.patterns == other.patterns
    }
}

impl Eq for ExcludePatterns {}

impl ExcludePatterns {
    /// Returns `true` when no user exclusion patterns are configured.
    ///
    /// Default exclusions (`.*` and `NOISE` lockfiles) still apply.
    ///
    /// # Examples
    ///
    /// ```
    /// use codefeed::ExcludePatterns;
    ///
    /// assert!(ExcludePatterns::default().is_empty());
    /// assert!(!ExcludePatterns::new(["*.log"])?.is_empty());
    /// # Ok::<(), codefeed::DomainError>(())
    /// ```
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Compiles `patterns` in order; blank lines, `#` comments, and bare `!` or `/` act as identity rules.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::Usage`] for an invalid glob,
    /// unsupported POSIX character class (`[[:digit:]]`), or rule-set compilation failure.
    pub fn new<I, S>(patterns: I) -> Result<Self, DomainError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut validated = Vec::new();
        for s in patterns {
            // Mirror `compile_gitignore`: strip leading UTF-8 BOMs so the same rule text compiles
            // identically from either source.
            let owned = s.into();
            let pattern = owned.trim_start_matches('\u{feff}');
            let trimmed =
                normalize_rule(pattern).map_err(|reason| invalid_pattern(pattern, reason))?;
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let body = trimmed
                .strip_prefix('!')
                .unwrap_or(trimmed)
                .trim_matches('/');
            if body.is_empty() {
                continue;
            }
            validated.push(trimmed.to_owned());
        }
        compile_patterns(validated)
    }

    /// Combines `self` and `other` in order (`self` rules followed by `other` rules).
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::Usage`] if the combined rules cannot be compiled, even if each
    /// input compiled separately.
    ///
    /// # Examples
    ///
    /// ```
    /// use codefeed::ExcludePatterns;
    ///
    /// let combined = ExcludePatterns::new(["*.log"])?
    ///     .try_combine(ExcludePatterns::new(["!keep.log"])?)?;
    /// assert!(!combined.is_empty());
    /// # Ok::<(), codefeed::DomainError>(())
    /// ```
    pub fn try_combine(mut self, other: Self) -> Result<Self, DomainError> {
        if self.is_empty() {
            return Ok(other);
        }
        if other.is_empty() {
            return Ok(self);
        }

        self.patterns.extend(other.patterns);
        compile_patterns(self.patterns)
    }

    /// Advances `prefix` by `segment` and checks exclusion rules (default + user patterns).
    ///
    /// Returns `None` when excluded, or `Some(extended)` when admitted.
    /// Excluded directories prune all descendants (`!` cannot re-include them).
    #[must_use]
    pub(crate) fn advance(&self, mut prefix: String, segment: &[u8]) -> Option<String> {
        push_match_segment(&mut prefix, segment);
        (!self.rules.matched(&prefix, true).is_ignore()).then_some(prefix)
    }

    /// Returns `true` if leaf file `segment` directly under `parent_prefix` is excluded by
    /// default or user patterns.
    #[must_use]
    pub(crate) fn excludes_leaf(&self, parent_prefix: &str, segment: &[u8]) -> bool {
        let sep = usize::from(!parent_prefix.is_empty());
        let mut path = String::with_capacity(parent_prefix.len() + sep + segment.len());
        path.push_str(parent_prefix);
        push_match_segment(&mut path, segment);
        self.rules.matched(&path, false).is_ignore()
    }
}

/// Compiles `bytes` as the `.gitignore` rules of `dir` after stripping leading UTF-8 BOMs.
///
/// Invalid UTF-8, unsupported POSIX named character classes, invalid globs (except unclosed `[`,
/// which Git treats as literal/non-matching), and rule-set compilation failures return a sanitized
/// [`ErrorDetail`].
pub(crate) fn compile_gitignore(dir: &Path, bytes: &[u8]) -> Result<Gitignore, ErrorDetail> {
    let text = str::from_utf8(bytes).map_err(|err| ErrorDetail::new(err.to_string()))?;
    // Matches `ignore::gitignore`: every leading BOM on the first line is stripped.
    let text = text.trim_start_matches('\u{feff}');
    let mut builder = GitignoreBuilder::new(dir);
    for (index, line) in text.lines().enumerate() {
        let trimmed = normalize_rule(line)
            .map_err(|reason| ErrorDetail::new(format!("line {}: {reason}", index + 1)))?;
        builder
            .add_line(None, trimmed)
            .map_err(|err| ErrorDetail::new(format!("line {}: {err}", index + 1)))?;
    }
    builder
        .build()
        .map_err(|err| ErrorDetail::new(err.to_string()))
}

/// Rejects POSIX character classes and trims unescaped trailing whitespace.
fn normalize_rule(line: &str) -> Result<&str, &'static str> {
    if has_posix_class(line) {
        return Err("POSIX character classes in globs are not supported");
    }
    Ok(trim_rule_end(line))
}

/// Returns `true` when the closest `.gitignore` layer in `innermost_first` matching `path`
/// excludes it. A `!` rule in a closer layer re-includes the path.
#[must_use]
pub(crate) fn is_ignored_by_layers<'a>(
    innermost_first: impl Iterator<Item = &'a Gitignore>,
    path: &Path,
    is_dir: bool,
) -> bool {
    innermost_first
        .map(|rules| rules.matched(path, is_dir))
        .find(|found| !found.is_none())
        .is_some_and(|found| found.is_ignore())
}

/// Trims trailing whitespace without discarding a backslash-escaped space.
fn trim_rule_end(pattern: &str) -> &str {
    let mut end = pattern.len();
    for (index, ch) in pattern.char_indices().rev() {
        if !ch.is_whitespace() {
            break;
        }
        if ch == ' ' {
            let before = &pattern[..index];
            if (before.len() - before.trim_end_matches('\\').len()) % 2 == 1 {
                break;
            }
        }
        end = index;
    }
    &pattern[..end]
}

/// Appends one path segment to a match prefix, joined with `/` when the prefix is not empty.
///
/// A `\` inside a segment is matched as U+FFFD on every platform, so it is never a separator and never
/// matches a `\` in a pattern. Invalid UTF-8 is matched by its lossy form.
fn push_match_segment(prefix: &mut String, segment: &[u8]) {
    if !prefix.is_empty() {
        prefix.push('/');
    }
    if let Ok(name) = str::from_utf8(segment)
        && !name.contains('\\')
    {
        prefix.push_str(name);
    } else {
        prefix.extend(
            String::from_utf8_lossy(segment)
                .chars()
                .map(|c| if c == '\\' { '\u{FFFD}' } else { c }),
        );
    }
}

/// Detects named classes inside bracket expressions, which `globset` would match as literal text.
///
/// A complete named class is unsupported even if its enclosing bracket expression is unclosed.
#[must_use]
fn has_posix_class(pattern: &str) -> bool {
    if pattern.starts_with('#') || !pattern.contains("[:") {
        return false;
    }
    let mut tail = pattern.as_bytes();
    while let Some((&byte, rest)) = tail.split_first() {
        tail = rest;
        match byte {
            b'\\' => tail = tail.get(1..).unwrap_or_default(),
            b'[' => {
                if let [b'!' | b'^', rest @ ..] = tail {
                    tail = rest;
                }
                // A closing bracket is literal when it is the first member of a class.
                let leading_literal = tail.strip_prefix(b"]");
                tail = leading_literal.unwrap_or(tail);
                let mut can_start_range = leading_literal.is_some();
                while let Some((&byte, rest)) = tail.split_first() {
                    tail = rest;
                    match (byte, tail) {
                        (b'\\', _) => tail = tail.get(1..).unwrap_or_default(),
                        (b']', _) => break,
                        (b'-', [end, rest @ ..]) if can_start_range && *end != b']' => {
                            // Git consumes the endpoint literally, even if it is `[`. A
                            // completed range cannot start another range.
                            tail = if *end == b'\\' {
                                rest.get(1..).unwrap_or_default()
                            } else {
                                rest
                            };
                            can_start_range = false;
                            continue;
                        }
                        (b'[', [b':', name @ ..]) => {
                            let len = name.iter().take_while(|c| c.is_ascii_alphabetic()).count();
                            if len > 0 && name[len..].starts_with(b":]") {
                                return true;
                            }
                        }
                        _ => {}
                    }
                    can_start_range = true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Keeps only the last occurrence of each normalized rule.
///
/// Under last-match-wins semantics an earlier occurrence of a rule is dominated by the identical
/// later occurrence for every path, so dropping it never changes any match outcome. This prevents
/// duplicated rule lists (for example two halves of a sharded `--exclude` set that both contain the
/// same rule) from needlessly exhausting the underlying regex/NFA budget.
fn dedup_patterns(patterns: Vec<String>) -> Vec<String> {
    let mut keep = vec![false; patterns.len()];
    let mut seen = std::collections::HashSet::with_capacity(patterns.len());
    for (idx, pattern) in patterns.iter().enumerate().rev() {
        keep[idx] = seen.insert(pattern.as_str());
    }
    patterns
        .into_iter()
        .zip(keep)
        .filter_map(|(pattern, kept)| kept.then_some(pattern))
        .collect()
}

fn compile_patterns(patterns: Vec<String>) -> Result<ExcludePatterns, DomainError> {
    let patterns = dedup_patterns(patterns);
    let mut builder = GitignoreBuilder::new("");
    for default_rule in std::iter::once(".*").chain(NOISE.iter().copied()) {
        builder
            .add_line(None, default_rule)
            .expect("default exclusion literals compile");
    }
    for pattern in &patterns {
        builder
            .add_line(None, pattern)
            .map_err(|err| invalid_pattern(pattern, err))?;
    }
    let rules = builder
        .build()
        .map_err(|err| DomainError::usage(format!("invalid exclude patterns: {err}")))?;
    Ok(ExcludePatterns { patterns, rules })
}

fn invalid_pattern(pattern: &str, reason: impl std::fmt::Display) -> DomainError {
    DomainError::usage(format!(
        "invalid value '{pattern}' for '--exclude <PATTERN>': {reason}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::path::{AdmittedDir, admit_dir, classify_segments};

    #[test]
    fn is_sensitive_filename_applies_each_rule() {
        // Sensitive prefixes match the start of the name, ignoring ASCII case.
        for prefix in SENSITIVE_PREFIXES {
            for name in [
                (*prefix).to_string(),
                prefix.to_ascii_uppercase(),
                format!("{prefix}.pub"),
            ] {
                assert!(is_sensitive_filename(name.as_bytes()), "{name}");
            }
            assert!(
                !is_sensitive_filename(format!("x{prefix}").as_bytes()),
                "x{prefix}"
            );
        }
        // Sensitive extensions match after the final dot, ignoring ASCII case.
        for ext in SENSITIVE_EXTENSIONS {
            for name in [
                format!("x.{ext}"),
                format!("X.{}", ext.to_ascii_uppercase()),
            ] {
                assert!(is_sensitive_filename(name.as_bytes()), "{name}");
            }
            assert!(
                !is_sensitive_filename(format!("x.{ext}s").as_bytes()),
                "x.{ext}s"
            );
        }
        for name in ["Cargo.toml", "main.rs", "Makefile", "environment.rs"] {
            assert!(!is_sensitive_filename(name.as_bytes()), "{name}");
        }
    }

    /// Whether `patterns` reject the path as the walk and the classifier apply it: a directory is
    /// rejected when admitting it returns `Ok(None)`, and a file when it classifies as `None` (Ignored).
    /// Paths exceeding `MAX_PATH_DEPTH` fail admission with `Err(DomainError)`.
    fn rejected(patterns: &ExcludePatterns, segments: &[&[u8]], is_dir: bool) -> bool {
        if !is_dir {
            let filtered = segments
                .iter()
                .copied()
                .filter(|seg| !seg.is_empty() && *seg != b".");
            return !matches!(
                classify_segments(filtered, patterns, MAX_PATH_DEPTH),
                Ok(Some(_))
            );
        }
        let mut dir = AdmittedDir::root();
        for name in segments {
            let Some(admitted) = admit_dir(dir, name, patterns) else {
                return true;
            };
            dir = admitted;
        }
        segments.len() > MAX_PATH_DEPTH
    }

    /// Whether the user patterns exclude the path. It must be rejected with these patterns but not
    /// with none, so hidden and noise names are never reported as user-excluded.
    fn excludes(patterns: &ExcludePatterns, segments: &[&[u8]], is_dir: bool) -> bool {
        rejected(patterns, segments, is_dir)
            && !rejected(&ExcludePatterns::default(), segments, is_dir)
    }

    #[test]
    fn new_accepts_identity_and_unclosed_bracket_and_rejects_invalid_rules() {
        // Blank lines, `#` comments, and bare `!` / `/` act as identity rules.
        let identity = ExcludePatterns::new([
            "",
            "   ",
            "#note",
            "# comment",
            "!",
            "! ",
            "!\t",
            "/",
            "/ ",
            "!/",
            "!/ ",
        ])
        .unwrap();
        assert_eq!(identity, ExcludePatterns::default());
        assert!(identity.is_empty());

        // Unclosed `[` is accepted identically to `compile_gitignore` (literal/non-matching).
        assert!(ExcludePatterns::new(["["]).is_ok());
        assert!(ExcludePatterns::new(["[\x1b[2J"]).is_ok());

        // A leading BOM is stripped like `compile_gitignore` does for `.gitignore` lines.
        let bom_rule = ExcludePatterns::new(["\u{feff}*.log"])
            .expect("BOM rule is stripped before compilation");
        assert!(excludes(&bom_rule, &[b"a.log"], false));

        for pattern in ["foo\\", "\x1b[2Jfoo\\"] {
            let Err(err) = ExcludePatterns::new([pattern]) else {
                panic!("expected rejection for {pattern:?}");
            };
            let rendered = err.to_string();
            assert!(!rendered.contains('\x1b'), "ESC leaked: {rendered:?}");
            let expected = format!(
                "invalid value '{}' for '--exclude <PATTERN>': ",
                crate::core::error::sanitize_single_line(pattern)
            );
            assert!(
                matches!(&err, DomainError::Usage(msg) if msg.starts_with(&expected)),
                "{pattern:?}: {err}"
            );
        }
        for pattern in [
            "/config[[:digit:]].txt",
            "/config[[:digit:].txt",
            "[[:digit:].txt",
            "*[!ab[:upper:]].txt",
            "[][:alpha:]]",
            "[-[:digit:]]",
            "[0-9-[:digit:]]",
        ] {
            assert!(
                matches!(
                    ExcludePatterns::new([pattern]),
                    Err(DomainError::Usage(detail)) if detail.contains("POSIX character classes")
                ),
                "{pattern:?}"
            );
        }
        // An escaped bracket or the characters ':digit:' in an ordinary class are not a POSIX class.
        for pattern in [r"config\[[:digit:].txt", "config[:digit:].txt"] {
            assert!(ExcludePatterns::new([pattern]).is_ok(), "{pattern:?}");
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn matching_rules_match_gitignore_semantics() {
        type MatchingCase<'a> = (&'a [&'a str], &'a [&'a [u8]], bool, bool);
        let cases: &[MatchingCase<'_>] = &[
            // Trailing whitespace is trimmed; `\ ` preserves a literal trailing space.
            (&["*.log "], &[b"a.log"], false, true),
            (&["a\\ "], &[b"a "], false, true),
            (&["a\\ "], &[b"a"], false, false),
            (&["-foo"], &[b"-foo"], false, true),
            (&["\\#literal"], &[b"#literal"], false, true),
            // Empty set excludes nothing.
            (&[], &[b"a", b"b.txt"], false, false),
            (&[], &[b"build"], true, false),
            // Unanchored patterns match at any depth, including directories and their descendants.
            (&["*.log"], &[b"a.log"], false, true),
            (&["*.log"], &[b"sub", b"deeper", b"a.log"], false, true),
            (&["*.log"], &[b"sub", b"a.txt"], false, false),
            (&["target"], &[b"target", b"debug", b"x.rs"], false, true),
            (&["target"], &[b"sub", b"target"], true, true),
            // Anchored patterns match from the source root only.
            (&["/top"], &[b"top"], false, true),
            (&["/top"], &[b"sub", b"top"], false, false),
            // Directory-only patterns require a directory segment.
            (&["build/"], &[b"build"], true, true),
            (&["build/"], &[b"build"], false, false),
            (&["build/"], &[b"build", b"out.txt"], false, true),
            (&["build/"], &[b"sub", b"build", b"out.txt"], false, true),
            // Negation reinclusively overrides earlier user rules, except under an excluded dir.
            (&["*.log", "!keep.log"], &[b"a.log"], false, true),
            (&["*.log", "!keep.log"], &[b"keep.log"], false, false),
            (
                &["*.log", "!keep.log"],
                &[b"sub", b"keep.log"],
                false,
                false,
            ),
            (&["build/", "!build/keep.txt"], &[b"build"], true, true),
            (
                &["build/", "!build/keep.txt"],
                &[b"build", b"keep.txt"],
                false,
                true,
            ),
            // Case-sensitive and non-UTF-8 lossy matching.
            (&["*.LOG"], &[b"a.LOG"], false, true),
            (&["*.LOG"], &[b"a.log"], false, false),
            (&["*.txt"], &[b"dir", b"\xff.txt"], false, true),
            // A `\` in a segment is matched as U+FFFD on every platform, never as a separator or escape.
            (&["secret.md"], &[b"docs\\secret.md"], false, false),
            (&["/docs/secret.md"], &[b"docs\\secret.md"], false, false),
            (&["docs\\\\secret.md"], &[b"docs\\secret.md"], false, false),
            (&["*.md"], &[b"docs\\secret.md"], false, true),
            // An open bracket as a range endpoint is literal and does not start a POSIX class.
            (&["[#-[:digit:]].txt"], &[b"A].txt"], false, true),
            (&["[#-[:digit:]].txt"], &[b"visible.txt"], false, false),
        ];

        for &(pats, segments, is_dir, expected) in cases {
            let ex = if pats.is_empty() {
                ExcludePatterns::default()
            } else {
                ExcludePatterns::new(pats.iter().copied()).expect("patterns are valid")
            };
            assert_eq!(
                excludes(&ex, segments, is_dir),
                expected,
                "patterns={pats:?}, is_dir={is_dir}"
            );
        }

        assert_eq!(
            ExcludePatterns::default(),
            ExcludePatterns::new(Vec::<String>::new()).unwrap()
        );
        assert!(!ExcludePatterns::new(["a"]).unwrap().is_empty());
        assert_eq!(
            ExcludePatterns::new(["a", "b"]).unwrap(),
            ExcludePatterns::new(["a", "b"]).unwrap()
        );
        assert_ne!(
            ExcludePatterns::new(["a"]).unwrap(),
            ExcludePatterns::new(["a", "b"]).unwrap()
        );
        assert_eq!(
            ExcludePatterns::new(["*.log"]).unwrap(),
            ExcludePatterns::new(["*.log   "]).unwrap()
        );

        let default = ExcludePatterns::default();
        assert!(rejected(
            &default,
            &[b".github", b"workflows", b"ci.yml"],
            false
        ));
        assert!(rejected(&default, &[b"Cargo.lock"], false));
        assert!(rejected(&default, &[b".env"], false));

        let reinclude_github = ExcludePatterns::new(["!.github/"]).unwrap();
        assert!(!rejected(
            &reinclude_github,
            &[b".github", b"workflows", b"ci.yml"],
            false
        ));
        assert!(rejected(&reinclude_github, &[b".github", b".env"], false));

        let reinclude_lock = ExcludePatterns::new(["!Cargo.lock"]).unwrap();
        assert!(!rejected(&reinclude_lock, &[b"Cargo.lock"], false));

        // T1: `.env*` remains blocked by `SENSITIVE_PREFIXES` even when `!` is passed.
        let reinclude_env = ExcludePatterns::new(["!.env", "!.env.local"]).unwrap();
        assert!(rejected(&reinclude_env, &[b".env"], false));
        assert!(rejected(&reinclude_env, &[b".env.local"], false));

        let depth_ex = ExcludePatterns::new(["file.txt"]).unwrap();
        let shallow: Vec<&[u8]> = std::iter::repeat_n(b"d".as_slice(), MAX_PATH_DEPTH)
            .chain(std::iter::once(b"file.txt".as_slice()))
            .collect();
        assert!(excludes(&depth_ex, &shallow, false));

        // Byte length does not block matching: a match within depth is found however long the prefix is.
        let head = "a".repeat(MAX_PATH_BYTES + 1);
        let long: [&[u8]; 2] = [head.as_bytes(), b"file.txt"];
        assert!(excludes(&depth_ex, &long, false));
    }

    fn ignores(rule: &Gitignore, path: &Path) -> bool {
        is_ignored_by_layers(std::iter::once(rule), path, false)
    }

    #[test]
    fn both_rule_sources_preserve_escaped_trailing_spaces() {
        let root = Path::new("repo");
        for pattern in ["notes\\  ", "notes\\ \t "] {
            let name = "notes ";
            let gitignore = compile_gitignore(root, pattern.as_bytes()).unwrap();
            let user = ExcludePatterns::new([pattern]).unwrap();
            assert!(ignores(&gitignore, &root.join(name)));
            assert!(user.excludes_leaf("", name.as_bytes()));
            assert!(!ignores(&gitignore, &root.join("notes")));
            assert!(!user.excludes_leaf("", b"notes"));
        }
        assert_eq!(trim_rule_end("notes\\\\  "), "notes\\\\");
    }

    #[test]
    fn compile_gitignore_strips_bom_skips_invalid_globs_and_rejects_bad_inputs() {
        let dir = Path::new("root");
        let bom = compile_gitignore(dir, "\u{feff}*.bak\n".as_bytes()).expect("BOM line parses");
        assert!(ignores(&bom, Path::new("root/x.bak")));

        let dat = compile_gitignore(dir, b"[\n*.dat\n").expect("valid gitignore lines parse");
        assert!(ignores(&dat, Path::new("root/z.dat")));

        // Every leading BOM is stripped, matching `ignore::gitignore`.
        let double_bom = compile_gitignore(dir, "\u{feff}\u{feff}*.bak\n".as_bytes())
            .expect("double BOM line parses");
        assert!(ignores(&double_bom, Path::new("root/x.bak")));

        let range = compile_gitignore(dir, b"[#-[:digit:]].txt\n")
            .expect("open bracket range endpoint parses");
        assert!(ignores(&range, Path::new("root/A].txt")));
        assert!(!ignores(&range, Path::new("root/visible.txt")));

        let err = compile_gitignore(dir, b"ok\n\xff\n").expect_err("non-UTF-8 line is rejected");
        assert_eq!(&*err, "invalid utf-8 sequence of 1 bytes from index 3");

        for rules in [
            b"/config[[:digit:]].txt\n".as_slice(),
            b"/config[[:digit:].txt\n",
            b"[[:digit:].txt\n",
            b"/config[[:digit:]].txt\\\nconfig1.txt\n",
        ] {
            let posix_err =
                compile_gitignore(dir, rules).expect_err("POSIX character class is rejected");
            assert!(posix_err.contains("POSIX character classes"), "{posix_err}");
        }
        assert!(compile_gitignore(dir, b"# /config[[:digit:]].txt\n").is_ok());

        let empty = compile_gitignore(dir, b"").expect("empty file parses");
        assert!(!ignores(&empty, Path::new("root/a.txt")));
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;

        fn name() -> impl Strategy<Value = String> {
            "[a-z]{1,8}"
        }

        fn pattern_vec() -> impl Strategy<Value = Vec<String>> {
            let pat = prop_oneof![
                name(),
                name().prop_map(|n| format!("!{n}")),
                name().prop_map(|n| format!("{n}/")),
                name().prop_map(|n| format!("*.{n}")),
            ];
            prop::collection::vec(pat, 0..4)
        }

        proptest! {
            #![proptest_config(crate::core::proptest_config())]

            /// Combining validated sets preserves the behavior of their concatenated rules.
            #[test]
            fn exclude_pattern_combination_matches_concatenated_rules(
                pa in pattern_vec(),
                pb in pattern_vec(),
                seg in "[a-z.]{1,8}",
            ) {
                let a = ExcludePatterns::new(pa.clone()).expect("valid patterns");
                let b = ExcludePatterns::new(pb.clone()).expect("valid patterns");
                let combined = a.try_combine(b).expect("small rule sets compile together");
                let concatenated = ExcludePatterns::new(pa.into_iter().chain(pb)).expect("valid concat");
                prop_assert_eq!(&combined, &concatenated);
                prop_assert_eq!(
                    combined.excludes_leaf("sub", seg.as_bytes()),
                    concatenated.excludes_leaf("sub", seg.as_bytes())
                );
                prop_assert_eq!(
                    combined.advance(String::new(), seg.as_bytes()),
                    concatenated.advance(String::new(), seg.as_bytes())
                );
            }

            /// Any text either compiles to a pattern set or is a usage error: it never panics, and a
            /// compiled set answers every query.
            #[test]
            fn arbitrary_patterns_compile_or_report_a_usage_error(
                pattern in prop::collection::vec(
                    prop::sample::select(&['a', 'b', '*', '?', '[', ']', '!', '#', '\\', ' ', '/', '-', '.', '\t'][..]),
                    0..10,
                ),
                candidate in "[a-c/.]{0,8}",
            ) {
                let pattern = String::from_iter(pattern);
                match ExcludePatterns::new([pattern.as_str()]) {
                    Ok(set) => {
                        let _ = set.excludes_leaf("", candidate.as_bytes());
                        let _ = set.advance(String::new(), candidate.as_bytes());
                    }
                    Err(err) => prop_assert!(matches!(err, DomainError::Usage(_)), "{:?}", err),
                }
            }

            /// A plain name excludes that name at any depth and leaves every other name as the empty
            /// pattern set classifies it.
            #[test]
            fn plain_name_excludes_only_that_name(n in name(), other in name()) {
                prop_assume!(n != other);
                let set = ExcludePatterns::new([n.as_str()]).unwrap();
                let none = ExcludePatterns::default();
                for is_dir in [false, true] {
                    prop_assert!(rejected(&set, &[n.as_bytes()], is_dir));
                    prop_assert!(rejected(&set, &[b"d", n.as_bytes()], is_dir));
                    prop_assert_eq!(
                        rejected(&set, &[other.as_bytes()], is_dir),
                        rejected(&none, &[other.as_bytes()], is_dir)
                    );
                }
            }

            /// A trailing `/` limits a pattern to directories: it excludes a directory of that name
            /// but leaves a file of that name as the empty pattern set classifies it.
            #[test]
            fn trailing_slash_pattern_matches_directories_only(n in name()) {
                let set = ExcludePatterns::new([format!("{n}/")]).unwrap();
                let none = ExcludePatterns::default();
                prop_assert!(rejected(&set, &[n.as_bytes()], true));
                prop_assert_eq!(
                    rejected(&set, &[n.as_bytes()], false),
                    rejected(&none, &[n.as_bytes()], false)
                );
            }

            /// `excludes_leaf` and `advance` match `rules.matched` across empty sets, backslashes,
            /// and non-UTF-8 bytes (`\xff`).
            #[test]
            fn excludes_leaf_and_advance_match_rules_with_special_bytes(
                use_empty in any::<bool>(),
                prefix in prop::sample::select(&["", "sub", "sub/deep"][..]),
                segment in prop::collection::vec(
                    prop::sample::select(&b"ab.\\rotlgx\xff"[..]),
                    1..12,
                ),
            ) {
                let set = if use_empty {
                    ExcludePatterns::default()
                } else {
                    ExcludePatterns::new(["*.log", "/root.txt", "sub/*.tmp", "*\u{FFFD}*"]).unwrap()
                };
                let mut path = prefix.to_string();
                push_match_segment(&mut path, &segment);
                prop_assert_eq!(
                    set.excludes_leaf(prefix, &segment),
                    set.rules.matched(&path, false).is_ignore()
                );
                let expected_advance = if set.rules.matched(&path, true).is_ignore() {
                    None
                } else {
                    Some(path)
                };
                prop_assert_eq!(set.advance(prefix.to_string(), &segment), expected_advance);
            }
        }
    }

    const LARGE_RULE_BATCH_SIZE: usize = 512 / std::mem::size_of::<usize>();

    fn large_rule(repeats: usize, suffix: impl std::fmt::Display) -> String {
        format!("/[ab]/{}{suffix}", "[cd]".repeat(repeats))
    }

    #[test]
    fn combining_duplicate_batches_reduces_to_single_rule() {
        let rule = large_rule(1536, "");
        let batch = ExcludePatterns::new(std::iter::repeat_n(rule.as_str(), LARGE_RULE_BATCH_SIZE))
            .expect("identical rules dedup to one");
        let single =
            ExcludePatterns::new(std::iter::once(rule.as_str())).expect("single rule compiles");
        // Exact duplicates collapse to their last occurrence without changing semantics.
        assert_eq!(batch, single);
        let combined = batch
            .clone()
            .try_combine(batch)
            .expect("duplicate rules dedup");
        assert_eq!(combined, single);
    }

    #[test]
    fn combining_distinct_large_batches_reports_regex_set_limit() {
        // The rules are distinct but each is as large as the original fixture, so dedup cannot help
        // and two batches together exceed the underlying regex/NFA budget (NFA states use more
        // memory on 64-bit targets; one batch fits, two do not).
        let rules: Vec<String> = (0..LARGE_RULE_BATCH_SIZE)
            .map(|i| large_rule(1535, i))
            .collect();
        // The second batch carries disjoint rules, so nothing dedups across the two sets and the
        // combined rule count doubles.
        let rules2: Vec<String> = (LARGE_RULE_BATCH_SIZE..2 * LARGE_RULE_BATCH_SIZE)
            .map(|i| large_rule(1535, i))
            .collect();
        let batch = ExcludePatterns::new(rules.iter().map(String::as_str))
            .expect("one batch fits the regex set limit");
        let second = ExcludePatterns::new(rules2.iter().map(String::as_str))
            .expect("a disjoint second batch also fits alone");

        assert!(matches!(
            batch.try_combine(second),
            Err(DomainError::Usage(_))
        ));
    }
}
