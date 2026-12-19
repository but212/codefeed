//! Relative path normalization, depth enforcement, and segment classification.

use std::ffi::OsStr;
use std::fmt::{Display, Formatter, Result as FmtResult};
use std::ops::Deref;
use std::path::{self, Path};
use std::str;

use memchr::memchr;

use crate::core::error::DomainError;
use crate::core::policy::{ExcludePatterns, MAX_PATH_BYTES, is_sensitive_filename};

/// Non-empty, normalized slash-separated relative UTF-8 path of at most `MAX_PATH_BYTES` bytes (I-03).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct NormalizedPath(String);

impl Deref for NormalizedPath {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Candidate path outcome from classification (I-03).
///
/// An entry is either a storable path or an unstorable entry (non-UTF-8 or exceeding `MAX_PATH_BYTES`)
/// counted as skipped outside storable budgets.
/// Ignored entries (hidden, conventional noise, sensitive patterns, or empty/root) are represented by `None`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Candidate {
    /// Normalized relative UTF-8 path within `MAX_PATH_BYTES`.
    Valid(NormalizedPath),
    /// Path that is not hidden/ignored but cannot be stored, because it is non-UTF-8 or longer
    /// than `MAX_PATH_BYTES`. Counted as skipped without occupying storable candidate slots.
    Unstorable,
}

/// Validated relative directory subpath for structural root scoping (`I-07`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Subpath(String);

impl Subpath {
    /// Creates a validated relative subpath, collapsing empty and `.` segments (including trailing `/`).
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidSource`] if `value` is empty, whitespace-only, absolute
    /// (starts with `/`), contains `\`, NUL, or ASCII control characters, or contains `..`
    /// segments.
    pub fn new(value: impl Into<String>) -> Result<Self, DomainError> {
        let raw = value.into();
        if raw.starts_with('/') || raw.contains('\\') || raw.bytes().any(|b| b < 0x20 || b == 0x7F)
        {
            return Err(DomainError::invalid_source(
                "--path must be a relative slash-separated path without control characters",
            ));
        }
        let mut segments = Vec::new();
        for seg in raw.split('/') {
            if seg == ".." {
                return Err(DomainError::invalid_source("invalid --path subpath"));
            }
            if !seg.is_empty() && seg != "." {
                segments.push(seg);
            }
        }
        if segments.is_empty() || segments.iter().all(|seg| seg.trim_ascii().is_empty()) {
            return Err(DomainError::invalid_source("invalid --path subpath"));
        }
        let normalized_len =
            segments.iter().map(|seg| seg.len()).sum::<usize>() + segments.len() - 1;
        if normalized_len == raw.len() {
            Ok(Self(raw))
        } else {
            Ok(Self(segments.join("/")))
        }
    }

    /// Validates that every subpath segment is a single normal path component on Windows
    /// (rejecting drive prefixes such as `C:`).
    #[cfg(windows)]
    pub(crate) fn validate_local(&self) -> Result<(), DomainError> {
        for segment in self.split('/') {
            let mut components = std::path::Path::new(segment).components();
            if !matches!(
                (components.next(), components.next()),
                (Some(std::path::Component::Normal(_)), None)
            ) {
                return Err(DomainError::invalid_source(format!(
                    "invalid --path subpath: {self}"
                )));
            }
        }
        Ok(())
    }
}

impl Deref for Subpath {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Display for Subpath {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str(&self.0)
    }
}

/// A directory whose ancestors passed structural and exclusion checks.
///
/// Built only by [`AdmittedDir::root`] and [`admit_dir`]; leaf depth (`<= max_path_depth`) is
/// enforced later by [`classify_leaf`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AdmittedDir {
    depth: usize,
    match_prefix: String,
    output_prefix: Option<String>,
}

/// Extends an output prefix with directory segment `name`, returning `None` on invalid UTF-8
/// or when the prefix would exceed `MAX_PATH_BYTES`.
fn advance_output_prefix(prefix: Option<String>, name: &[u8]) -> Option<String> {
    let mut prefix = prefix?;
    let segment = str::from_utf8(name).ok()?;
    if prefix.len() + segment.len() >= MAX_PATH_BYTES {
        return None;
    }
    prefix.push_str(segment);
    prefix.push('/');
    Some(prefix)
}

impl AdmittedDir {
    /// The source root, which has no ancestors to check.
    pub(crate) const fn root() -> Self {
        Self {
            depth: 0,
            match_prefix: String::new(),
            output_prefix: Some(String::new()),
        }
    }
}

/// Structural segment invariant (I-03): non-empty, not `.` or `..`, and no `/`.
fn is_valid_segment(name: &[u8]) -> bool {
    !name.is_empty() && name != b"." && name != b".." && memchr(b'/', name).is_none()
}

/// Admits directory `name` under `dir`, returning `None` if structurally invalid or excluded.
///
/// Extends `dir`'s prefixes in place (O(len(name))).
#[must_use]
pub(crate) fn admit_dir(
    dir: AdmittedDir,
    name: &[u8],
    exclude: &ExcludePatterns,
) -> Option<AdmittedDir> {
    if !is_valid_segment(name) {
        return None;
    }
    let match_prefix = exclude.advance(dir.match_prefix, name)?;
    let output_prefix = advance_output_prefix(dir.output_prefix, name);
    Some(AdmittedDir {
        depth: dir.depth + 1,
        match_prefix,
        output_prefix,
    })
}

/// Classifies file `name` directly under `parent`, enforcing `max_path_depth` for non-ignored
/// candidates.
///
/// Check order: structural segment validity (`I-03`), exclusion rules (default + user),
/// sensitive name (`T1`), `max_path_depth`, then UTF-8 and `MAX_PATH_BYTES` check.
///
/// # Errors
///
/// Returns [`DomainError::InvalidMetadata`] when a non-ignored leaf lies beneath more than
/// `max_path_depth` ancestor directories.
pub(crate) fn classify_leaf(
    parent: &AdmittedDir,
    name: &[u8],
    exclude: &ExcludePatterns,
    max_path_depth: usize,
) -> Result<Option<Candidate>, DomainError> {
    if !is_valid_segment(name) {
        return Ok(None);
    }
    if exclude.excludes_leaf(&parent.match_prefix, name) {
        return Ok(None);
    }
    if is_sensitive_filename(name) {
        return Ok(None);
    }
    if parent.depth > max_path_depth {
        return Err(DomainError::invalid_metadata(
            "path exceeds maximum directory depth",
        ));
    }

    if let (Some(prefix), Ok(segment)) = (parent.output_prefix.as_deref(), str::from_utf8(name))
        && prefix.len() + segment.len() <= MAX_PATH_BYTES
    {
        let mut s = String::with_capacity(prefix.len() + segment.len());
        s.push_str(prefix);
        s.push_str(segment);
        return Ok(Some(Candidate::Valid(NormalizedPath(s))));
    }

    Ok(Some(Candidate::Unstorable))
}

/// Classifies normalized relative path segments into [`Option<Candidate>`].
///
/// # Errors
///
/// Returns [`DomainError::InvalidMetadata`] when a non-ignored leaf lies beneath more than
/// `max_path_depth` ancestor directories.
pub(crate) fn classify_segments<'a>(
    segments: impl Iterator<Item = &'a [u8]>,
    exclude: &ExcludePatterns,
    max_path_depth: usize,
) -> Result<Option<Candidate>, DomainError> {
    let mut it = segments.peekable();
    let mut dir = AdmittedDir::root();
    while let Some(seg) = it.next() {
        if it.peek().is_none() {
            return classify_leaf(&dir, seg, exclude, max_path_depth);
        }
        match admit_dir(dir, seg, exclude) {
            Some(admitted) => dir = admitted,
            None => return Ok(None),
        }
    }
    Ok(None)
}

/// Returns the parent directory of `path`, or `.` when `path` is a bare filename.
#[must_use]
pub(crate) fn output_parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Splits an output file path into `(parent_dir, file_name)`, rejecting directory-suffixed paths
/// (`out/`, `out/.`) or paths without a filename component.
pub(crate) fn split_output_path(path: &Path) -> Result<(&Path, &OsStr), DomainError> {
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

    let file_name = (!has_dir_syntax)
        .then(|| path.file_name())
        .flatten()
        .ok_or_else(|| DomainError::usage("output path has no filename"))?;
    Ok((output_parent_dir(path), file_name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::policy::MAX_PATH_DEPTH;

    /// Classifies raw relative path bytes into [`Option<Candidate>`] after dropping empty and `.` segments.
    fn classify_path_segments(
        rel: &[u8],
        exclude: &ExcludePatterns,
    ) -> Result<Option<Candidate>, DomainError> {
        let segments = rel
            .split(|&b| b == b'/')
            .filter(|seg| !seg.is_empty() && *seg != b".");
        classify_segments(segments, exclude, MAX_PATH_DEPTH)
    }

    #[test]
    fn leaf_and_long_paths_handle_exclusions_and_max_path_bytes() {
        // Twenty-one bytes per directory: the prefix passes `MAX_PATH_BYTES` long before the final segment.
        let dir = "d".repeat(20);
        let mut segments: Vec<&[u8]> = (0..220).map(|_| dir.as_bytes()).collect();
        segments.push(b"x.log".as_slice());

        let exclude = ExcludePatterns::new(["*.log"]).unwrap();
        let joined = segments.join(&b'/');
        assert!(matches!(
            classify_path_segments(&joined, &exclude),
            Ok(None)
        ));
        // Without the exclusion the path is over `MAX_PATH_BYTES`, so it is unstorable (I-03).
        assert!(matches!(
            classify_path_segments(&joined, &ExcludePatterns::default()),
            Ok(Some(Candidate::Unstorable))
        ));

        // I-03: a `Valid` path is at most `MAX_PATH_BYTES` bytes. One byte more is `Unstorable`.
        for prefix in ["", "src/"] {
            let classify = |total: usize| {
                let leaf = "f".repeat(total - prefix.len());
                let raw = format!("{prefix}{leaf}");
                classify_path_segments(raw.as_bytes(), &ExcludePatterns::default())
            };
            assert!(
                matches!(
                    classify(MAX_PATH_BYTES),
                    Ok(Some(Candidate::Valid(path))) if path.len() == MAX_PATH_BYTES
                ),
                "prefix {prefix:?}: at the limit"
            );
            assert!(
                matches!(
                    classify(MAX_PATH_BYTES + 1),
                    Ok(Some(Candidate::Unstorable))
                ),
                "prefix {prefix:?}: one byte over the limit should be unstorable"
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn classification_corpus_is_stable() {
        // Pins the observable outcome of every check, including check order, the depth window, and the
        // trailing separator of non-UTF-8 prefixes. Both the archive and the local walk rely on it.
        fn deep(n: usize, tail: &[u8]) -> Vec<&[u8]> {
            std::iter::repeat_n(b"d".as_slice(), n)
                .chain(std::iter::once(tail))
                .collect()
        }
        let valid = |p: &str| -> Result<Option<Candidate>, ()> {
            Ok(Some(Candidate::Valid(NormalizedPath(p.into()))))
        };
        let unstorable = || -> Result<Option<Candidate>, ()> { Ok(Some(Candidate::Unstorable)) };
        let ignored = || -> Result<Option<Candidate>, ()> { Ok(None) };
        let depth_err = || -> Result<Option<Candidate>, ()> { Err(()) };

        let exclude = ExcludePatterns::new(["build/", "*.log", "/top"]).unwrap();
        let none = ExcludePatterns::default();
        let max = MAX_PATH_DEPTH;

        let mut build_past_depth = deep(max, b"build");
        build_past_depth.push(b"x.txt");
        let mut hidden_past_depth = deep(max, b".h");
        hidden_past_depth.push(b"x");
        let max_valid = format!("{}file.txt", "d/".repeat(max));
        let hidden_deep: Vec<&[u8]> = std::iter::once(b".hidden".as_slice())
            .chain(std::iter::repeat_n(b"d".as_slice(), 300))
            .chain(std::iter::once(b"file.txt".as_slice()))
            .collect();
        let mut excluded_past_depth = vec![b"build".as_slice()];
        excluded_past_depth.extend(deep(max + 1, b"file.txt"));
        let max_dir = "d".repeat(MAX_PATH_BYTES);

        let cases = vec![
            (
                vec![b"src".as_slice(), b"main.rs"],
                &exclude,
                valid("src/main.rs"),
            ),
            (vec![b".git".as_slice(), b"config"], &exclude, ignored()),
            (
                vec![b"src".as_slice(), b".hid", b"x.rs"],
                &exclude,
                ignored(),
            ),
            (vec![b"build".as_slice(), b"main.rs"], &exclude, ignored()),
            (
                vec![b"src".as_slice(), b"build", b"x.txt"],
                &exclude,
                ignored(),
            ),
            (vec![b"src".as_slice(), b"a.log"], &exclude, ignored()),
            (vec![b"top".as_slice(), b"x.rs"], &exclude, ignored()),
            (
                vec![b"sub".as_slice(), b"top", b"x.rs"],
                &exclude,
                valid("sub/top/x.rs"),
            ),
            (
                vec![b"src".as_slice(), b"build"],
                &exclude,
                valid("src/build"),
            ),
            (vec![b"src".as_slice(), b"Cargo.lock"], &exclude, ignored()),
            (
                vec![b"src".as_slice(), b"\xff\xfe", b"main.rs"],
                &exclude,
                unstorable(),
            ),
            (vec![b"\xff".as_slice(), b"x.rs"], &exclude, unstorable()),
            (vec![b"src".as_slice(), b"\xff.rs"], &exclude, unstorable()),
            (
                vec![b"a".as_slice(), b"b", b"c.rs"],
                &none,
                valid("a/b/c.rs"),
            ),
            (
                vec![b"a".as_slice(), b"b", b"\xff", b"x.rs"],
                &none,
                unstorable(),
            ),
            (
                vec![b"a".as_slice(), b"\xff", b"b", b"c.rs"],
                &none,
                unstorable(),
            ),
            (
                vec![b"\xff".as_slice(), b"build", b"x"],
                &exclude,
                ignored(),
            ),
            (vec![b"build".as_slice(), b"\xff"], &exclude, ignored()),
            (vec![b"\xff".as_slice(), b"a.log"], &exclude, ignored()),
            (vec![b"\xff.log".as_slice()], &exclude, ignored()),
            (vec![b"\xff".as_slice(), b"id_rsa"], &none, ignored()),
            (
                vec![b"docs\\secret.md".as_slice()],
                &exclude,
                valid("docs\\secret.md"),
            ),
            (deep(max, b"file.txt"), &none, valid(&max_valid)),
            (deep(max, b"a.log"), &exclude, ignored()),
            (deep(max + 1, b"x.rs"), &none, depth_err()),
            (deep(max + 1, b"a.log"), &exclude, ignored()),
            (deep(max + 1, b"Cargo.lock"), &none, ignored()),
            (build_past_depth, &exclude, ignored()),
            (hidden_past_depth, &none, ignored()),
            (hidden_deep, &none, ignored()),
            (excluded_past_depth.clone(), &exclude, ignored()),
            (excluded_past_depth, &none, depth_err()),
            // A sensitive name is ignored even when its final segment is not UTF-8.
            (vec![b"dir".as_slice(), b"id_rsa\xff.key"], &none, ignored()),
            (vec![b"secret\xff.key".as_slice()], &none, ignored()),
            (
                vec![b"dir".as_slice(), b"credentials\xff"],
                &none,
                ignored(),
            ),
            (vec![b"notes\xff.txt".as_slice()], &none, unstorable()),
            // Noise names match exactly: an invalid byte makes `Cargo.lock` a different name.
            (vec![b"Cargo.lock\xff".as_slice()], &none, unstorable()),
            // A directory segment at `MAX_PATH_BYTES` makes `DirPrefix` unstorable.
            (vec![max_dir.as_bytes(), b"f"], &none, unstorable()),
        ];
        for (segments, exclude, expected) in cases {
            let joined = segments.join(&b'/');
            let actual = classify_path_segments(&joined, exclude)
                .map_err(|err| assert!(matches!(err, DomainError::InvalidMetadata(_))));
            assert_eq!(actual, expected, "segments: {segments:?}");
        }
    }

    #[test]
    fn subpath_validates_and_normalizes_segments() {
        assert_eq!(&*Subpath::new("crates/core").unwrap(), "crates/core");
        assert_eq!(&*Subpath::new("crates/core/").unwrap(), "crates/core");
        assert_eq!(&*Subpath::new("./crates//./core/").unwrap(), "crates/core");
        assert_eq!(&*Subpath::new("my dir/sub").unwrap(), "my dir/sub");
        assert_eq!(
            Subpath::new("a/b/c")
                .unwrap()
                .split('/')
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );

        let long = "a".repeat(5000);
        assert_eq!(&*Subpath::new(long.clone()).unwrap(), long);

        for rejected in [
            "",
            "   ",
            "/",
            ".",
            "./.",
            "..",
            "crates/../core",
            "crates/..",
            "a/../../b",
            "/crates/core",
            "crates\\core",
            "crates\0core",
            "crates\ncore",
            "crates\x7fcore",
        ] {
            assert!(Subpath::new(rejected).is_err(), "{rejected:?}");
        }
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;

        const POOL: &[&[u8]] = &[
            b"",
            b".",
            b"..",
            b".hidden",
            b"a",
            b"src",
            b"main.rs",
            b"id_rsa",
            b"Cargo.lock",
            b"\xff",
        ];

        proptest! {
            #![proptest_config(crate::core::proptest_config())]

            /// A valid candidate is the `/`-join of the input segments once empty and `.` segments are
            /// dropped, so it never has an empty segment, a leading slash, or a trailing slash. A
            /// non-UTF-8 candidate carries a prefix that is empty or ends in a single `/`.
            #[test]
            fn classified_paths_are_normalized(
                segments in prop::collection::vec(prop::sample::select(POOL), 0..8)
            ) {
                let kept: Vec<&[u8]> = segments
                    .iter()
                    .copied()
                    .filter(|seg| !seg.is_empty() && *seg != b".")
                    .collect();
                let joined = segments.join(&b'/');
                let result = classify_path_segments(&joined, &ExcludePatterns::default());
                match result {
                    Ok(Some(Candidate::Valid(path))) => {
                        let expected: Vec<&str> = kept
                            .iter()
                            .map(|seg| str::from_utf8(seg).expect("valid candidates are UTF-8"))
                            .collect();
                        prop_assert_eq!(&*path, expected.join("/"));
                        prop_assert!(!path.is_empty());
                        prop_assert!(path.split('/').all(|seg| !seg.is_empty() && seg != "."));
                    }
                    Ok(Some(Candidate::Unstorable) | None) => {}
                    Err(_) => {
                        prop_assert!(false, "{} segments cannot exceed MAX_PATH_DEPTH", kept.len());
                    }
                }
            }
        }
    }
}
