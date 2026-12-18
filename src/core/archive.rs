//! Tar archive protocol rules: PAX revision parsing and tar entry path normalization.

use std::str;

use memchr::memchr;

use crate::core::error::DomainError;
use crate::core::path::{AdmittedDir, Candidate, NormalizedPath, admit_dir, classify_leaf};
use crate::core::policy::ExcludePatterns;
use crate::core::source::Subpath;

/// Parses a 40- or 64-hex-character commit SHA from a `comment=<sha>` PAX record.
#[must_use]
pub(crate) fn parse_pax_comment(bytes: &[u8]) -> Option<String> {
    str::from_utf8(bytes).ok()?.lines().find_map(|line| {
        let trimmed = line.trim_ascii();
        let payload = match trimmed.split_once(' ') {
            Some((len, rest)) if len.bytes().all(|b| b.is_ascii_digit()) => rest,
            _ => trimmed,
        };
        let comment = payload.strip_prefix("comment=")?.trim_ascii();

        (matches!(comment.len(), 40 | 64) && comment.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| comment.to_owned())
    })
}

/// Outcome of normalizing and classifying one regular tar file entry path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TarEntry {
    /// Entry is a valid normalized file path (inside `subpath` when present).
    Valid(NormalizedPath),
    /// Entry path is non-UTF-8 or exceeds `MAX_PATH_BYTES`.
    Unstorable,
    /// Entry is an ignored/excluded file beneath `subpath`, proving the directory exists.
    SubpathPresent,
    /// Entry is ignored, outside `subpath`, or the archive/subpath root itself.
    Outside,
}

/// Strips leading `.` and the first root segment, collapses `/` and `.`, and reduces `..`.
fn reduce_tar_segments(raw_bytes: &[u8]) -> Result<Option<Vec<&[u8]>>, DomainError> {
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
    if &trimmed[..slash_index] == b".." {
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
    Ok(Some(reduced))
}

/// Strips `subpath` segments from `reduced`, returning the remaining relative segments.
fn strip_subpath_prefix<'a, 'b>(
    reduced: &'a [&'b [u8]],
    subpath: &Subpath,
) -> Option<&'a [&'b [u8]]> {
    let mut rest = reduced;
    for seg in subpath.split('/') {
        let (first, tail) = rest.split_first()?;
        if *first != seg.as_bytes() {
            return None;
        }
        rest = tail;
    }
    Some(rest)
}

/// Normalizes a raw regular-file tar entry path (strips leading `.` and the first root segment,
/// collapses `/` and `.`, reduces `..`), optionally scoping under `subpath`, and classifies it.
///
/// User exclusions and `max_path_depth` apply relative to `subpath` when present.
/// Returns `Err(DomainError)` on root escape (`..` past root), NUL, or when `subpath` matches a
/// regular file entry.
pub(crate) fn normalize_tar_entry_path(
    raw_bytes: &[u8],
    subpath: Option<&Subpath>,
    exclude: &ExcludePatterns,
    max_path_depth: usize,
) -> Result<TarEntry, DomainError> {
    let Some(reduced) = reduce_tar_segments(raw_bytes)? else {
        return Ok(TarEntry::Outside);
    };
    let (segments, on_ignored) = match subpath {
        Some(sp) => {
            let Some(rest) = strip_subpath_prefix(&reduced, sp) else {
                return Ok(TarEntry::Outside);
            };
            if rest.is_empty() {
                return Err(DomainError::invalid_source("subpath is not a directory"));
            }
            (rest, TarEntry::SubpathPresent)
        }
        None => (reduced.as_slice(), TarEntry::Outside),
    };
    Ok(
        match classify_tar_segments(segments.iter().copied(), exclude, max_path_depth)? {
            Some(Candidate::Valid(path, ())) => TarEntry::Valid(path),
            Some(Candidate::Unstorable) => TarEntry::Unstorable,
            None => on_ignored,
        },
    )
}

/// Probes a non-regular tar entry (directory or symlink) against `subpath`.
///
/// Returns `Ok(true)` if `is_dir` and the entry is at or inside `subpath`.
/// Returns `Err(DomainError::InvalidSource)` if `!is_dir` and the entry is at `subpath` itself.
pub(crate) fn probe_tar_subpath_entry(
    raw_bytes: &[u8],
    is_dir: bool,
    subpath: &Subpath,
) -> Result<bool, DomainError> {
    let Some(reduced) = reduce_tar_segments(raw_bytes)? else {
        return Ok(false);
    };
    let Some(rest) = strip_subpath_prefix(&reduced, subpath) else {
        return Ok(false);
    };
    if is_dir {
        return Ok(true);
    }
    if rest.is_empty() {
        return Err(DomainError::invalid_source("subpath is not a directory"));
    }
    Ok(false)
}

/// Classifies normalized tar segments into [`Option<Candidate>`].
///
/// Check order per segment: structural (`I-03`), exclusion rules, then sensitive name (`T1`) and
/// depth (`max_path_depth`) when a non-ignored leaf candidate is reached.
fn classify_tar_segments<'a>(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::normalized_path;
    use crate::core::policy::MAX_PATH_DEPTH;

    #[test]
    fn parses_git_archive_pax_comment() {
        let pax_header = b"52 comment=c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950\n";
        assert_eq!(
            parse_pax_comment(pax_header),
            Some("c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950".into())
        );

        let direct_comment = b"comment=c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950\n";
        assert_eq!(
            parse_pax_comment(direct_comment),
            Some("c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950".into())
        );

        let invalid = b"52 comment=not-a-sha\n";
        assert_eq!(parse_pax_comment(invalid), None);

        // A non-UTF-8 PAX record is not a commit SHA, and the parser must not panic.
        let non_utf8 = b"comment=\xFF\xFEc1863c8b05c5d2db4030bc8c8a7d2f10bda4a950\n";
        assert_eq!(parse_pax_comment(non_utf8), None);

        // Only exactly 40 or 64 hex characters are a commit SHA.
        let boundary = [
            ("a".repeat(39), false),
            ("a".repeat(40), true),
            ("a".repeat(41), false),
            ("a".repeat(63), false),
            ("a".repeat(64), true),
            ("a".repeat(65), false),
        ];
        for (sha, valid) in boundary {
            let line = format!("comment={sha}\n");
            assert_eq!(parse_pax_comment(line.as_bytes()).is_some(), valid, "{sha}");
        }
        let non_hex = format!("comment={}g\n", "a".repeat(39));
        assert_eq!(parse_pax_comment(non_hex.as_bytes()), None);

        let empty = b"";
        assert_eq!(parse_pax_comment(empty), None);

        // Only a decimal length may precede the record; any other prefix word voids it.
        let prefixed = format!("ab comment={}\n", "a".repeat(40));
        assert_eq!(parse_pax_comment(prefixed.as_bytes()), None);
    }

    #[test]
    fn normalizes_archive_entry_path_correctly() {
        let exclude = ExcludePatterns::new(["build/", "/src/", "repo-root"]).unwrap();
        let exclude_cases: [(&[u8], TarEntry); 4] = [
            (b"repo-root/build/x.txt", TarEntry::Outside),
            (b"repo-root/src/main.rs", TarEntry::Outside),
            (
                b"repo-root/lib/src/x.rs",
                TarEntry::Valid(normalized_path("lib/src/x.rs")),
            ),
            // The root directory itself is never matched, so the `repo-root` pattern keeps nothing out.
            (
                b"repo-root/lib/main.rs",
                TarEntry::Valid(normalized_path("lib/main.rs")),
            ),
        ];
        let norm = |raw: &[u8], ex: &ExcludePatterns| {
            normalize_tar_entry_path(raw, None, ex, MAX_PATH_DEPTH)
        };
        for (raw, expected) in exclude_cases {
            assert_eq!(norm(raw, &exclude).unwrap(), expected, "{raw:?}");
        }

        // (raw entry path, expected status). Covers root stripping, slash and `.` collapsing,
        // trailing separators, dots inside names, policy exclusion, and non-UTF-8 prefixes.
        let ok_cases: [(&[u8], TarEntry); 19] = [
            (
                b"but212-codefeed-c1863c8/src/main.rs",
                TarEntry::Valid(normalized_path("src/main.rs")),
            ),
            (
                b"repo-root//src/main.rs",
                TarEntry::Valid(normalized_path("src/main.rs")),
            ),
            (
                b"repo-root///deep//nested/./file.txt",
                TarEntry::Valid(normalized_path("deep/nested/file.txt")),
            ),
            (
                b"repo-root/././a.rs",
                TarEntry::Valid(normalized_path("a.rs")),
            ),
            (
                b"repo-root/src/a.rs/",
                TarEntry::Valid(normalized_path("src/a.rs")),
            ),
            (
                b"repo-root/src/a.rs///",
                TarEntry::Valid(normalized_path("src/a.rs")),
            ),
            (
                b"repo-root/a..b.txt",
                TarEntry::Valid(normalized_path("a..b.txt")),
            ),
            (
                b"repo-root/dir../x",
                TarEntry::Valid(normalized_path("dir../x")),
            ),
            (b"but212-codefeed-c1863c8/", TarEntry::Outside),
            (b"but212-codefeed-c1863c8///", TarEntry::Outside),
            (b"but212-codefeed-c1863c8", TarEntry::Outside),
            (b"///", TarEntry::Outside),
            (b"./", TarEntry::Outside),
            (b"", TarEntry::Outside),
            // Classification itself is pinned by `path::classification_corpus_is_stable`; one
            // ignored and one unstorable row show that the archive delegates to it.
            (b"repo-root/Cargo.lock", TarEntry::Outside),
            (b"repo-root/\xff\xfe", TarEntry::Unstorable),
            // Free-group `..` cancellation within archive root
            (
                b"repo-root/src/../main.rs",
                TarEntry::Valid(normalized_path("main.rs")),
            ),
            (
                b"repo-root/.hidden/../etc/passwd",
                TarEntry::Valid(normalized_path("etc/passwd")),
            ),
            (b"repo-root/src/..", TarEntry::Outside),
        ];
        let default_exclude = ExcludePatterns::default();
        for (raw, expected) in ok_cases {
            assert_eq!(norm(raw, &default_exclude).unwrap(), expected, "{raw:?}");
        }

        // Rejected: root escape (`..`, `.` root) and embedded NUL
        assert_eq!(
            norm(b"./repo-root/src/main.rs", &default_exclude).unwrap(),
            TarEntry::Valid(normalized_path("src/main.rs"))
        );
        assert_eq!(norm(b"./", &default_exclude).unwrap(), TarEntry::Outside);
        assert_eq!(norm(b"./.", &default_exclude).unwrap(), TarEntry::Outside);
    }

    #[test]
    fn rejects_invalid_and_scopes_subpath_tar_entries() {
        let default_exclude = ExcludePatterns::default();
        let norm = |raw: &[u8], ex: &ExcludePatterns| {
            normalize_tar_entry_path(raw, None, ex, MAX_PATH_DEPTH)
        };

        let err_cases: [&[u8]; 6] = [
            b"../etc/passwd",
            b"./../etc/passwd",
            b"repo-root/../etc/passwd",
            b"repo-root/src/../../root",
            b"repo-root/certs/privkey.key\0",
            b"repo-root\0/src/main.rs",
        ];
        for raw in err_cases {
            assert!(norm(raw, &default_exclude).is_err(), "{raw:?}");
        }

        // The limit itself is pinned by `path::classification_corpus_is_stable`; this checks that
        // the archive reports a depth failure as invalid metadata.
        let excessive_depth_path = format!(
            "repo-root/{}/file.txt",
            vec!["d"; MAX_PATH_DEPTH + 1].join("/")
        );
        let err = norm(excessive_depth_path.as_bytes(), &default_exclude)
            .expect_err("one level past the limit must be rejected");
        assert!(
            err.to_string()
                .contains("path exceeds maximum directory depth"),
            "unexpected message: {err}"
        );

        // Subpath scoping: segment-boundary matching, stripping, and file-vs-dir check.
        let sp = Subpath::new("crates/core").unwrap();
        assert_eq!(
            normalize_tar_entry_path(
                b"repo-root/crates/core/src/lib.rs",
                Some(&sp),
                &default_exclude,
                MAX_PATH_DEPTH
            )
            .unwrap(),
            TarEntry::Valid(normalized_path("src/lib.rs"))
        );
        assert_eq!(
            normalize_tar_entry_path(
                b"repo-root/crates/core_ext/src/lib.rs",
                Some(&sp),
                &default_exclude,
                MAX_PATH_DEPTH
            )
            .unwrap(),
            TarEntry::Outside
        );
        assert_eq!(
            normalize_tar_entry_path(
                b"repo-root/crates/core/Cargo.lock",
                Some(&sp),
                &default_exclude,
                MAX_PATH_DEPTH
            )
            .unwrap(),
            TarEntry::SubpathPresent
        );
        assert!(
            normalize_tar_entry_path(
                b"repo-root/crates/core",
                Some(&sp),
                &default_exclude,
                MAX_PATH_DEPTH
            )
            .is_err()
        );
        assert!(probe_tar_subpath_entry(b"repo-root/crates/core/", true, &sp).unwrap());
        assert!(!probe_tar_subpath_entry(b"repo-root/crates/core_ext/", true, &sp).unwrap());
        assert!(probe_tar_subpath_entry(b"repo-root/crates/core", false, &sp).is_err());
        assert!(!probe_tar_subpath_entry(b"repo-root/crates/core/link", false, &sp).unwrap());
        let deep_dir = format!(
            "repo-root/crates/core/{}/",
            vec!["d"; MAX_PATH_DEPTH + 2].join("/")
        );
        assert!(probe_tar_subpath_entry(deep_dir.as_bytes(), true, &sp).unwrap());
    }
}
