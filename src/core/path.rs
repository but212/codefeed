//! Relative path normalization, depth enforcement, and segment classification.

use std::ops::Deref;
use std::str;

use memchr::memchr;

use crate::core::error::DomainError;
use crate::core::policy::{
    ExcludePatterns, MAX_PATH_BYTES, MAX_PATH_DEPTH, is_hidden_segment, is_ignored_filename,
};

/// Non-empty, normalized slash-separated relative UTF-8 path of at most `MAX_PATH_BYTES` bytes (I-03).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct NormalizedPath(String);

impl Deref for NormalizedPath {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Candidate path outcome from classification, optionally carrying a read body (I-03).
///
/// An entry is either a storable path (with `()` at classification, a local path for dispatch, or a worker reply receiver in local pipeline slots)
/// or an unstorable entry (non-UTF-8 or exceeding `MAX_PATH_BYTES`) counted as skipped outside storable budgets.
/// Ignored entries (hidden, conventional noise, sensitive patterns, or empty/root) are represented by `None`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Candidate<B = ()> {
    /// Normalized relative UTF-8 path within `MAX_PATH_BYTES`.
    Valid(NormalizedPath, B),
    /// Path that is not hidden/ignored but cannot be stored, because it is non-UTF-8 or longer
    /// than `MAX_PATH_BYTES`. Counted as skipped without occupying storable candidate slots.
    Unstorable,
}

/// Normalizes a raw tar entry path (strips leading `.` and root prefix, collapses `/` and `.`, reduces `..`) and classifies it.
///
/// User exclusions match relative to the stripped root after free-group `..` cancellation.
/// Returns `Err(DomainError)` on root escape (`..` past root) or NUL;
/// `Ok(None)` if root/empty/ignored; `Candidate::Unstorable` if non-UTF-8 or over `MAX_PATH_BYTES`
/// (and not hidden/ignored); `Ok(Some(Candidate::Valid(path, ())))` otherwise.
pub(crate) fn normalize_tar_entry_path(
    raw_bytes: &[u8],
    exclude: &ExcludePatterns,
) -> Result<Option<Candidate>, DomainError> {
    if memchr(0, raw_bytes).is_some() {
        return Err(DomainError::invalid_metadata(
            "Tar entry path contains NUL byte",
        ));
    }
    let start = raw_bytes
        .iter()
        .position(|&b| b != b'/')
        .unwrap_or(raw_bytes.len());
    let end = raw_bytes
        .iter()
        .rposition(|&b| b != b'/')
        .map_or(start, |i| i + 1);
    let mut trimmed = &raw_bytes[start..end];
    while let Some(rest) = trimmed.strip_prefix(b"./") {
        let next = rest.iter().position(|&b| b != b'/').unwrap_or(rest.len());
        trimmed = &rest[next..];
    }
    if trimmed.is_empty() || trimmed == b"." {
        return Ok(None);
    }

    let Some(slash_index) = memchr(b'/', trimmed) else {
        if trimmed == b".." {
            return Err(DomainError::invalid_metadata(
                "Tar entry contains directory traversal (..)",
            ));
        }
        return Ok(None);
    };

    let root_seg = &trimmed[..slash_index];
    if root_seg == b".." {
        return Err(DomainError::invalid_metadata(
            "Tar entry contains directory traversal (..)",
        ));
    }

    let rel = &trimmed[slash_index + 1..];
    let mut reduced: Vec<&[u8]> = Vec::new();
    for seg in rel
        .split(|&b| b == b'/')
        .filter(|seg| !seg.is_empty() && *seg != b".")
    {
        if seg == b".." {
            if reduced.pop().is_none() {
                return Err(DomainError::invalid_metadata(
                    "Tar entry contains directory traversal (..)",
                ));
            }
        } else {
            reduced.push(seg);
        }
    }

    classify_segments(reduced.into_iter(), exclude)
}

/// Classifies raw relative path bytes into [`Option<Candidate>`] after dropping empty and `.` segments.
#[cfg(test)]
fn classify_path_segments(
    rel: &[u8],
    exclude: &ExcludePatterns,
) -> Result<Option<Candidate>, DomainError> {
    classify_segments(
        rel.split(|&b| b == b'/')
            .filter(|seg| !seg.is_empty() && *seg != b"."),
        exclude,
    )
}

/// Classifies normalized segments into [`Option<Candidate>`].
///
/// Check order per segment: hidden (policy), user exclusion, depth (`MAX_PATH_DEPTH`), then
/// noise/sensitive on the leaf. Produces a [`NormalizedPath`] or `Candidate::Unstorable`.
fn classify_segments<'a>(
    segments: impl Iterator<Item = &'a [u8]>,
    exclude: &ExcludePatterns,
) -> Result<Option<Candidate>, DomainError> {
    let mut it = segments.peekable();

    let mut dir = AdmittedDir::root();
    while let Some(seg) = it.next() {
        if it.peek().is_none() {
            return Ok(classify_leaf(&dir, seg, exclude));
        }
        match admit_dir(dir, seg, exclude, "Tar entry path")? {
            Some(admitted) => dir = admitted,
            None => return Ok(None),
        }
    }
    Ok(None)
}

/// A directory that passed hidden, user-exclusion, and depth (`<= MAX_PATH_DEPTH`) checks.
///
/// Built only by [`AdmittedDir::root`] and [`admit_dir`], so holding one guarantees every ancestor
/// was checked and `depth <= MAX_PATH_DEPTH`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AdmittedDir {
    depth: usize,
    match_prefix: String,
    output: DirPrefix,
}

/// Output prefix of an admitted directory, ending in `/` or empty at the root.
///
/// Transitions monotonically to `Unstorable` on the first non-UTF-8 segment or when exceeding
/// `MAX_PATH_BYTES`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DirPrefix {
    Utf8(String),
    Unstorable,
}

impl DirPrefix {
    /// Extends the prefix with directory segment `name`, transitioning to `Unstorable` on invalid
    /// UTF-8 or when the prefix would exceed `MAX_PATH_BYTES`.
    #[must_use]
    fn advance(self, name: &[u8]) -> Self {
        if let Self::Utf8(mut prefix) = self
            && let Ok(segment) = str::from_utf8(name)
            && prefix.len() + segment.len() < MAX_PATH_BYTES
        {
            prefix.push_str(segment);
            prefix.push('/');
            return Self::Utf8(prefix);
        }
        Self::Unstorable
    }
}

impl AdmittedDir {
    /// The source root, which has no ancestors to check.
    pub(crate) const fn root() -> Self {
        Self {
            depth: 0,
            match_prefix: String::new(),
            output: DirPrefix::Utf8(String::new()),
        }
    }
}

/// Admits directory `name` under `dir`, returning `Ok(None)` if hidden or user-excluded, or
/// `Err(DomainError::InvalidMetadata)` if entering it would exceed `MAX_PATH_DEPTH`.
///
/// Extends `dir`'s prefixes in place (O(len(name))).
pub(crate) fn admit_dir(
    dir: AdmittedDir,
    name: &[u8],
    exclude: &ExcludePatterns,
    subject: &str,
) -> Result<Option<AdmittedDir>, DomainError> {
    let AdmittedDir {
        depth,
        match_prefix,
        output,
    } = dir;
    if is_hidden_segment(name) {
        return Ok(None);
    }
    let Some(match_prefix) = exclude.advance(match_prefix, name) else {
        return Ok(None);
    };
    let next_depth = depth + 1;
    if next_depth > MAX_PATH_DEPTH {
        return Err(DomainError::invalid_metadata(format!(
            "{subject} exceeds maximum directory depth"
        )));
    }
    Ok(Some(AdmittedDir {
        depth: next_depth,
        match_prefix,
        output: output.advance(name),
    }))
}

/// Classifies file `name` directly under `parent`. The checks on `parent`'s ancestors (including
/// `MAX_PATH_DEPTH`) already ran in [`admit_dir`], so only the file itself is classified here.
///
/// Check order: hidden segment, user exclusion, noise or sensitive name, then UTF-8 and
/// `MAX_PATH_BYTES` check.
#[must_use]
pub(crate) fn classify_leaf(
    parent: &AdmittedDir,
    name: &[u8],
    exclude: &ExcludePatterns,
) -> Option<Candidate> {
    if is_hidden_segment(name) {
        return None;
    }
    if exclude.excludes_leaf(&parent.match_prefix, name) {
        return None;
    }
    if is_ignored_filename(name) {
        return None;
    }

    if let (DirPrefix::Utf8(prefix), Ok(segment)) = (&parent.output, str::from_utf8(name))
        && prefix.len() + segment.len() <= MAX_PATH_BYTES
    {
        let mut s = String::with_capacity(prefix.len() + segment.len());
        s.push_str(prefix);
        s.push_str(segment);
        return Some(Candidate::Valid(NormalizedPath(s), ()));
    }

    Some(Candidate::Unstorable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::policy::MAX_PATH_DEPTH;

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
                    Ok(Some(Candidate::Valid(path, ()))) if path.len() == MAX_PATH_BYTES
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
        fn segs<'a>(parts: &[&'a [u8]]) -> Vec<&'a [u8]> {
            parts.to_vec()
        }
        fn deep(n: usize, tail: &[u8]) -> Vec<&[u8]> {
            std::iter::repeat_n(b"d".as_slice(), n)
                .chain(std::iter::once(tail))
                .collect()
        }
        let valid = |p: &str| -> Result<Option<Candidate>, ()> {
            Ok(Some(Candidate::Valid(NormalizedPath(p.into()), ())))
        };
        let nonutf8 =
            |_identity: &[u8]| -> Result<Option<Candidate>, ()> { Ok(Some(Candidate::Unstorable)) };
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
        let max_dir_identity = format!("{max_dir}/f");

        let cases = vec![
            (segs(&[b"src", b"main.rs"]), &exclude, valid("src/main.rs")),
            (segs(&[b".git", b"config"]), &exclude, ignored()),
            (segs(&[b"src", b".hid", b"x.rs"]), &exclude, ignored()),
            (segs(&[b"build", b"main.rs"]), &exclude, ignored()),
            (segs(&[b"src", b"build", b"x.txt"]), &exclude, ignored()),
            (segs(&[b"src", b"a.log"]), &exclude, ignored()),
            (segs(&[b"top", b"x.rs"]), &exclude, ignored()),
            (
                segs(&[b"sub", b"top", b"x.rs"]),
                &exclude,
                valid("sub/top/x.rs"),
            ),
            (segs(&[b"src", b"build"]), &exclude, valid("src/build")),
            (segs(&[b"src", b"Cargo.lock"]), &exclude, ignored()),
            (
                segs(&[b"src", b"\xff\xfe", b"main.rs"]),
                &exclude,
                nonutf8(b"src/\xff\xfe/main.rs"),
            ),
            (segs(&[b"\xff", b"x.rs"]), &exclude, nonutf8(b"\xff/x.rs")),
            (
                segs(&[b"src", b"\xff.rs"]),
                &exclude,
                nonutf8(b"src/\xff.rs"),
            ),
            (segs(&[b"a", b"b", b"c.rs"]), &none, valid("a/b/c.rs")),
            (
                segs(&[b"a", b"b", b"\xff", b"x.rs"]),
                &none,
                nonutf8(b"a/b/\xff/x.rs"),
            ),
            (
                segs(&[b"a", b"\xff", b"b", b"c.rs"]),
                &none,
                nonutf8(b"a/\xff/b/c.rs"),
            ),
            (segs(&[b"\xff", b"build", b"x"]), &exclude, ignored()),
            (segs(&[b"build", b"\xff"]), &exclude, ignored()),
            (segs(&[b"\xff", b"a.log"]), &exclude, ignored()),
            (segs(&[b"\xff.log"]), &exclude, ignored()),
            (segs(&[b"\xff", b"id_rsa"]), &none, ignored()),
            (
                segs(&[b"docs\\secret.md"]),
                &exclude,
                valid("docs\\secret.md"),
            ),
            (deep(max, b"file.txt"), &none, valid(&max_valid)),
            (deep(max, b"a.log"), &exclude, ignored()),
            (deep(max + 1, b"x.rs"), &none, depth_err()),
            (deep(max + 1, b"a.log"), &exclude, depth_err()),
            (deep(max + 1, b"Cargo.lock"), &none, depth_err()),
            (build_past_depth, &exclude, ignored()),
            (hidden_past_depth, &none, ignored()),
            (hidden_deep, &none, ignored()),
            (excluded_past_depth.clone(), &exclude, ignored()),
            (excluded_past_depth, &none, depth_err()),
            // A sensitive name is ignored even when its final segment is not UTF-8.
            (segs(&[b"dir", b"id_rsa\xff.key"]), &none, ignored()),
            (segs(&[b"secret\xff.key"]), &none, ignored()),
            (segs(&[b"dir", b"credentials\xff"]), &none, ignored()),
            (segs(&[b"notes\xff.txt"]), &none, nonutf8(b"notes\xff.txt")),
            // Noise names match exactly: an invalid byte makes `Cargo.lock` a different name.
            (
                segs(&[b"Cargo.lock\xff"]),
                &none,
                nonutf8(b"Cargo.lock\xff"),
            ),
            // A directory segment at `MAX_PATH_BYTES` makes `DirPrefix` unstorable.
            (
                segs(&[max_dir.as_bytes(), b"f"]),
                &none,
                nonutf8(max_dir_identity.as_bytes()),
            ),
        ];
        for (segments, exclude, expected) in cases {
            let joined = segments.join(&b'/');
            let actual = classify_path_segments(&joined, exclude)
                .map_err(|err| assert!(matches!(err, DomainError::InvalidMetadata(_))));
            assert_eq!(actual, expected, "segments: {segments:?}");
        }
    }

    #[test]
    fn normalizes_archive_entry_path_correctly() {
        let exclude = ExcludePatterns::new(["build/", "/src/", "repo-root"]).unwrap();
        let exclude_cases: [(&[u8], Option<Candidate>); 4] = [
            (b"repo-root/build/x.txt", None),
            (b"repo-root/src/main.rs", None),
            (
                b"repo-root/lib/src/x.rs",
                Some(Candidate::Valid(NormalizedPath("lib/src/x.rs".into()), ())),
            ),
            // The root directory itself is never matched, so the `repo-root` pattern keeps nothing out.
            (
                b"repo-root/lib/main.rs",
                Some(Candidate::Valid(NormalizedPath("lib/main.rs".into()), ())),
            ),
        ];
        for (raw, expected) in exclude_cases {
            assert_eq!(
                normalize_tar_entry_path(raw, &exclude).unwrap(),
                expected,
                "{raw:?}"
            );
        }

        // (raw entry path, expected status). Covers root stripping, slash and `.` collapsing,
        // trailing separators, dots inside names, policy exclusion, and non-UTF-8 prefixes.
        let ok_cases: [(&[u8], Option<Candidate>); 19] = [
            (
                b"but212-codefeed-c1863c8/src/main.rs",
                Some(Candidate::Valid(NormalizedPath("src/main.rs".into()), ())),
            ),
            (
                b"repo-root//src/main.rs",
                Some(Candidate::Valid(NormalizedPath("src/main.rs".into()), ())),
            ),
            (
                b"repo-root///deep//nested/./file.txt",
                Some(Candidate::Valid(
                    NormalizedPath("deep/nested/file.txt".into()),
                    (),
                )),
            ),
            (
                b"repo-root/././a.rs",
                Some(Candidate::Valid(NormalizedPath("a.rs".into()), ())),
            ),
            (
                b"repo-root/src/a.rs/",
                Some(Candidate::Valid(NormalizedPath("src/a.rs".into()), ())),
            ),
            (
                b"repo-root/src/a.rs///",
                Some(Candidate::Valid(NormalizedPath("src/a.rs".into()), ())),
            ),
            (
                b"repo-root/a..b.txt",
                Some(Candidate::Valid(NormalizedPath("a..b.txt".into()), ())),
            ),
            (
                b"repo-root/dir../x",
                Some(Candidate::Valid(NormalizedPath("dir../x".into()), ())),
            ),
            (b"but212-codefeed-c1863c8/", None),
            (b"but212-codefeed-c1863c8///", None),
            (b"but212-codefeed-c1863c8", None),
            (b"///", None),
            (b"./", None),
            (b"", None),
            // Classification itself is pinned by `path::classification_corpus_is_stable`; one
            // ignored and one unstorable row show that the archive delegates to it.
            (b"repo-root/Cargo.lock", None),
            (b"repo-root/\xff\xfe", Some(Candidate::Unstorable)),
            // Free-group `..` cancellation within archive root
            (
                b"repo-root/src/../main.rs",
                Some(Candidate::Valid(NormalizedPath("main.rs".into()), ())),
            ),
            (
                b"repo-root/.hidden/../etc/passwd",
                Some(Candidate::Valid(NormalizedPath("etc/passwd".into()), ())),
            ),
            (b"repo-root/src/..", None),
        ];
        let default_exclude = ExcludePatterns::default();
        for (raw, expected) in ok_cases {
            assert_eq!(
                normalize_tar_entry_path(raw, &default_exclude).unwrap(),
                expected,
                "{raw:?}"
            );
        }

        // Rejected: root escape (`..`, `.` root) and embedded NUL
        assert_eq!(
            normalize_tar_entry_path(b"./repo-root/src/main.rs", &default_exclude).unwrap(),
            Some(Candidate::Valid(
                crate::core::normalized_path("src/main.rs"),
                ()
            ))
        );
        assert_eq!(
            normalize_tar_entry_path(b"./", &default_exclude).unwrap(),
            None
        );
        assert_eq!(
            normalize_tar_entry_path(b"./.", &default_exclude).unwrap(),
            None
        );

        let err_cases: [&[u8]; 6] = [
            b"../etc/passwd",
            b"./../etc/passwd",
            b"repo-root/../etc/passwd",
            b"repo-root/src/../../root",
            b"repo-root/certs/privkey.key\0",
            b"repo-root\0/src/main.rs",
        ];
        for raw in err_cases {
            assert!(
                normalize_tar_entry_path(raw, &default_exclude).is_err(),
                "{raw:?}"
            );
        }

        // The limit itself is pinned by `path::classification_corpus_is_stable`; this checks that
        // the archive reports a depth failure as invalid metadata naming the entry kind.
        let excessive_depth_path = format!(
            "repo-root/{}/file.txt",
            vec!["d"; MAX_PATH_DEPTH + 1].join("/")
        );
        let err = normalize_tar_entry_path(excessive_depth_path.as_bytes(), &default_exclude)
            .expect_err("one level past the limit must be rejected");
        assert!(
            err.to_string()
                .contains("Tar entry path exceeds maximum directory depth"),
            "unexpected message: {err}"
        );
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
                    Ok(Some(Candidate::Valid(path, ()))) => {
                        let expected: Vec<&str> = kept
                            .iter()
                            .map(|seg| str::from_utf8(seg).expect("valid candidates are UTF-8"))
                            .collect();
                        prop_assert_eq!(&*path, expected.join("/"));
                        prop_assert!(!path.is_empty());
                        prop_assert!(path.split('/').all(|seg| !seg.is_empty() && seg != "."));
                    }
                    Ok(Some(Candidate::Unstorable)) => {}
                    Ok(None) => {}
                    Err(_) => {
                        prop_assert!(false, "{} segments cannot exceed MAX_PATH_DEPTH", kept.len());
                    }
                }
            }
        }
    }
}
