//! Tar archive protocol rules: PAX revision parsing, path normalization, and byte-budget state.

use std::str;

use memchr::memchr;
use tar::EntryType;

use crate::core::error::DomainError;
use crate::core::path::{Candidate, NormalizedPath, Subpath, classify_segments};
use crate::core::policy::{ExcludePatterns, MAX_ARCHIVE_BYTES, MAX_ARCHIVE_HEADER_BYTES};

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

/// Tar entry kind and `--path` scope relevant to path classification and subpath probing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TarEntryKind<'a> {
    Regular(Option<&'a Subpath>),
    Directory(&'a Subpath),
    Symlink(&'a Subpath),
}

impl<'a> TarEntryKind<'a> {
    /// Maps a raw tar entry type to a classification kind under optional `--path` scoping.
    ///
    /// Regular and continuous entries are always classified; directories and symlinks are only
    /// relevant when probing a subpath.
    #[must_use]
    pub(crate) const fn from_entry_type(
        entry_type: EntryType,
        subpath: Option<&'a Subpath>,
    ) -> Option<Self> {
        match (entry_type, subpath) {
            (EntryType::Regular | EntryType::Continuous, _) => Some(Self::Regular(subpath)),
            (EntryType::Directory, Some(subpath)) => Some(Self::Directory(subpath)),
            (EntryType::Symlink, Some(subpath)) => Some(Self::Symlink(subpath)),
            _ => None,
        }
    }
}

/// Outcome of normalizing and classifying one tar entry path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TarEntry {
    /// Entry is a valid storable candidate file (inside `subpath` when present).
    Valid(NormalizedPath),
    /// Entry is a candidate file whose path cannot be stored (non-UTF-8 or over `MAX_PATH_BYTES`).
    Unstorable,
    /// Entry is an ignored/excluded file or directory beneath/at `subpath`, proving it exists.
    SubpathPresent,
    /// Entry is ignored, outside `subpath`, or the archive/subpath root itself.
    Outside,
}

/// Strips leading `.` and the first root segment, collapses `/` and `.`, and reduces `..`.
fn reduce_segments(raw_bytes: &[u8]) -> Result<Option<Vec<&[u8]>>, DomainError> {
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

/// Normalizes a raw tar entry path (strips leading `.` and the first root segment, collapses `/`
/// and `.`, reduces `..`), optionally scoping under `subpath`, and classifies it by `kind`.
///
/// User exclusions and `max_path_depth` apply relative to `subpath` when present (for regular
/// entries only). Returns `Err(DomainError)` on root escape (`..` past root), NUL, or when
/// `subpath` matches a regular file or symlink entry.
pub(crate) fn classify_tar_entry(
    raw_bytes: &[u8],
    kind: TarEntryKind<'_>,
    exclude: &ExcludePatterns,
    max_path_depth: usize,
) -> Result<TarEntry, DomainError> {
    let Some(reduced) = reduce_segments(raw_bytes)? else {
        return Ok(TarEntry::Outside);
    };
    let (segments, on_ignored) = match kind {
        TarEntryKind::Regular(None) => (reduced.as_slice(), TarEntry::Outside),
        TarEntryKind::Regular(Some(subpath)) => {
            let Some(rest) = strip_subpath_prefix(&reduced, subpath) else {
                return Ok(TarEntry::Outside);
            };
            if rest.is_empty() {
                return Err(DomainError::invalid_source("subpath is not a directory"));
            }
            (rest, TarEntry::SubpathPresent)
        }
        TarEntryKind::Directory(subpath) => {
            return Ok(if strip_subpath_prefix(&reduced, subpath).is_some() {
                TarEntry::SubpathPresent
            } else {
                TarEntry::Outside
            });
        }
        TarEntryKind::Symlink(subpath) => {
            let Some(rest) = strip_subpath_prefix(&reduced, subpath) else {
                return Ok(TarEntry::Outside);
            };
            return if rest.is_empty() {
                Err(DomainError::invalid_source("subpath is not a directory"))
            } else {
                Ok(TarEntry::Outside)
            };
        }
    };
    Ok(
        match classify_segments(segments.iter().copied(), exclude, max_path_depth)? {
            Some(Candidate::Valid(path)) => TarEntry::Valid(path),
            Some(Candidate::Unstorable) => TarEntry::Unstorable,
            None => on_ignored,
        },
    )
}

/// Which stream limit a read overran. Recorded on [`MeterState`] so the failure cannot be mistaken
/// for a transport error once tar or gzip wrap the `io::Error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Overrun {
    /// One `Entries::next` call read more than `MAX_ARCHIVE_HEADER_BYTES` (I-05).
    Header,
    /// The decompressed stream is longer than `MAX_ARCHIVE_BYTES`.
    Decompressed,
}

impl Overrun {
    /// Human-readable error message for this overrun.
    #[must_use]
    pub(crate) const fn message(self) -> &'static str {
        match self {
            Self::Header => "tar entry header exceeds MAX_ARCHIVE_HEADER_BYTES",
            Self::Decompressed => "decompressed archive exceeds MAX_ARCHIVE_BYTES",
        }
    }

    /// Converts this overrun into a [`DomainError::InvalidMetadata`].
    #[must_use]
    pub(crate) fn into_domain_error(self) -> DomainError {
        DomainError::invalid_metadata(self.message())
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "compile-time assertion verifies MAX_ARCHIVE_HEADER_BYTES fits in u32"
)]
const HEADER_BUDGET_U32: u32 = {
    assert!(MAX_ARCHIVE_HEADER_BYTES <= u32::MAX as u64);
    MAX_ARCHIVE_HEADER_BYTES as u32
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MeterStateInner {
    /// Active stream metering within configured budgets.
    Active {
        /// Bytes left for the armed call, or `None` while disarmed (unmetered).
        header_remaining: Option<u32>,
        /// Decompressed bytes and reconstructed sparse holes charged so far.
        total: u64,
    },
    /// Latched policy overrun; all subsequent operations fail closed.
    Overrun(Overrun),
}

/// Active metering state (`total <= MAX_ARCHIVE_BYTES`) or a latched overrun (I-05).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MeterState(MeterStateInner);

const _: () = assert!(size_of::<MeterState>() == 16);

impl MeterState {
    /// Creates an initial disarmed metering state with zero charged bytes.
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self(MeterStateInner::Active {
            header_remaining: None,
            total: 0,
        })
    }

    /// Arms `MAX_ARCHIVE_HEADER_BYTES` while active; latched overruns remain unchanged.
    #[must_use]
    pub(crate) const fn arm_header(self) -> Self {
        match self.0 {
            MeterStateInner::Active { total, .. } => Self(MeterStateInner::Active {
                header_remaining: Some(HEADER_BUDGET_U32),
                total,
            }),
            MeterStateInner::Overrun(_) => self,
        }
    }

    /// Disarms the header budget while active; latched overruns remain unchanged.
    #[must_use]
    pub(crate) const fn disarm_header(self) -> Self {
        match self.0 {
            MeterStateInner::Active { total, .. } => Self(MeterStateInner::Active {
                header_remaining: None,
                total,
            }),
            MeterStateInner::Overrun(_) => self,
        }
    }

    /// Returns the latched [`Overrun`], if any.
    #[must_use]
    pub(crate) const fn overrun(self) -> Option<Overrun> {
        match self.0 {
            MeterStateInner::Overrun(overrun) => Some(overrun),
            MeterStateInner::Active { .. } => None,
        }
    }

    /// Returns active `(header_remaining, total)` or the latched [`Overrun`].
    const fn active(self) -> Result<(Option<u32>, u64), Overrun> {
        match self.0 {
            MeterStateInner::Active {
                header_remaining,
                total,
            } => Ok((header_remaining, total)),
            MeterStateInner::Overrun(overrun) => Err(overrun),
        }
    }

    /// Decompressed bytes and reconstructed sparse holes charged so far.
    pub(crate) const fn total(self) -> Result<u64, Overrun> {
        match self.0 {
            MeterStateInner::Active { total, .. } => Ok(total),
            MeterStateInner::Overrun(overrun) => Err(overrun),
        }
    }

    /// Largest read allowed now. The total allows one byte past its limit, so an overrun is detected
    /// rather than mistaken for end of stream.
    pub(crate) fn read_limit(self, requested: usize) -> (Self, Result<usize, Overrun>) {
        let (header_remaining, total) = match self.active() {
            Ok(active) => active,
            Err(overrun) => return (self, Err(overrun)),
        };
        let total_cap = (MAX_ARCHIVE_BYTES - total) + 1;
        let cap = match header_remaining {
            Some(0) if requested > 0 => {
                return (
                    Self(MeterStateInner::Overrun(Overrun::Header)),
                    Err(Overrun::Header),
                );
            }
            Some(remaining) => u64::from(remaining).min(total_cap),
            None => total_cap,
        };
        let allowed = cap.min(requested as u64);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "allowed <= requested as u64, so it fits in usize"
        )]
        (self, Ok(allowed as usize))
    }

    /// Accounts for physical bytes read or sparse holes reconstructed.
    pub(crate) const fn record(self, read: u64) -> (Self, Result<(), Overrun>) {
        let (header_remaining, total) = match self.active() {
            Ok(active) => active,
            Err(overrun) => return (self, Err(overrun)),
        };
        if read > MAX_ARCHIVE_BYTES - total {
            return (
                Self(MeterStateInner::Overrun(Overrun::Decompressed)),
                Err(Overrun::Decompressed),
            );
        }
        let next_header = match header_remaining {
            Some(remaining) => {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "clamped to u32::MAX when read > u32::MAX"
                )]
                let used = if read > u32::MAX as u64 {
                    u32::MAX
                } else {
                    read as u32
                };
                Some(remaining.saturating_sub(used))
            }
            None => None,
        };
        (
            Self(MeterStateInner::Active {
                header_remaining: next_header,
                total: total + read,
            }),
            Ok(()),
        )
    }

    /// Checks whether a sparse entry of logical `size` fits within remaining decompressed budget.
    pub(crate) const fn check_sparse(self, size: u64) -> (Self, Result<(), Overrun>) {
        let (_, total) = match self.active() {
            Ok(active) => active,
            Err(overrun) => return (self, Err(overrun)),
        };
        if size > MAX_ARCHIVE_BYTES - total {
            return (
                Self(MeterStateInner::Overrun(Overrun::Decompressed)),
                Err(Overrun::Decompressed),
            );
        }
        (self, Ok(()))
    }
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

    fn classify_regular(raw: &[u8], ex: &ExcludePatterns) -> Result<TarEntry, DomainError> {
        classify_tar_entry(raw, TarEntryKind::Regular(None), ex, MAX_PATH_DEPTH)
    }

    #[test]
    fn normalizes_archive_entry_path_correctly() {
        let valid = |p: &str| TarEntry::Valid(normalized_path(p));
        let exclude = ExcludePatterns::new(["build/", "/src/", "repo-root"]).unwrap();
        let exclude_cases: [(&[u8], TarEntry); 4] = [
            (b"repo-root/build/x.txt", TarEntry::Outside),
            (b"repo-root/src/main.rs", TarEntry::Outside),
            (b"repo-root/lib/src/x.rs", valid("lib/src/x.rs")),
            // The root directory itself is never matched, so the `repo-root` pattern keeps nothing out.
            (b"repo-root/lib/main.rs", valid("lib/main.rs")),
        ];
        for (raw, expected) in exclude_cases {
            assert_eq!(
                classify_regular(raw, &exclude).unwrap(),
                expected,
                "{raw:?}"
            );
        }

        // (raw entry path, expected status). Covers root stripping, slash and `.` collapsing,
        // trailing separators, dots inside names, policy exclusion, and non-UTF-8 prefixes.
        let ok_cases: [(&[u8], TarEntry); 19] = [
            (b"but212-codefeed-c1863c8/src/main.rs", valid("src/main.rs")),
            (b"repo-root//src/main.rs", valid("src/main.rs")),
            (
                b"repo-root///deep//nested/./file.txt",
                valid("deep/nested/file.txt"),
            ),
            (b"repo-root/././a.rs", valid("a.rs")),
            (b"repo-root/src/a.rs/", valid("src/a.rs")),
            (b"repo-root/src/a.rs///", valid("src/a.rs")),
            (b"repo-root/a..b.txt", valid("a..b.txt")),
            (b"repo-root/dir../x", valid("dir../x")),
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
            (b"repo-root/src/../main.rs", valid("main.rs")),
            (b"repo-root/.hidden/../etc/passwd", valid("etc/passwd")),
            (b"repo-root/src/..", TarEntry::Outside),
        ];
        let default_exclude = ExcludePatterns::default();
        for (raw, expected) in ok_cases {
            assert_eq!(
                classify_regular(raw, &default_exclude).unwrap(),
                expected,
                "{raw:?}"
            );
        }

        // Rejected: root escape (`..`, `.` root) and embedded NUL
        assert_eq!(
            classify_regular(b"./repo-root/src/main.rs", &default_exclude).unwrap(),
            valid("src/main.rs")
        );
        assert_eq!(
            classify_regular(b"./", &default_exclude).unwrap(),
            TarEntry::Outside
        );
        assert_eq!(
            classify_regular(b"./.", &default_exclude).unwrap(),
            TarEntry::Outside
        );
    }

    #[test]
    fn rejects_invalid_and_scopes_subpath_tar_entries() {
        let default_exclude = ExcludePatterns::default();

        let err_cases: [&[u8]; 6] = [
            b"../etc/passwd",
            b"./../etc/passwd",
            b"repo-root/../etc/passwd",
            b"repo-root/src/../../root",
            b"repo-root/certs/privkey.key\0",
            b"repo-root\0/src/main.rs",
        ];
        for raw in err_cases {
            assert!(classify_regular(raw, &default_exclude).is_err(), "{raw:?}");
        }

        // The limit itself is pinned by `path::classification_corpus_is_stable`; this checks that
        // the archive reports a depth failure as invalid metadata.
        let excessive_depth_path = format!(
            "repo-root/{}/file.txt",
            vec!["d"; MAX_PATH_DEPTH + 1].join("/")
        );
        let err = classify_regular(excessive_depth_path.as_bytes(), &default_exclude)
            .expect_err("one level past the limit must be rejected");
        assert!(
            err.to_string()
                .contains("path exceeds maximum directory depth"),
            "unexpected message: {err}"
        );

        // Subpath scoping: segment-boundary matching, stripping, and file-vs-dir check.
        let subpath = Subpath::new("crates/core").unwrap();
        let classify =
            |raw: &[u8], kind| classify_tar_entry(raw, kind, &default_exclude, MAX_PATH_DEPTH);
        assert_eq!(
            classify(
                b"repo-root/crates/core/src/lib.rs",
                TarEntryKind::Regular(Some(&subpath))
            )
            .unwrap(),
            TarEntry::Valid(normalized_path("src/lib.rs"))
        );
        assert_eq!(
            classify(
                b"repo-root/crates/core_ext/src/lib.rs",
                TarEntryKind::Regular(Some(&subpath))
            )
            .unwrap(),
            TarEntry::Outside
        );
        assert_eq!(
            classify(
                b"repo-root/crates/core/Cargo.lock",
                TarEntryKind::Regular(Some(&subpath))
            )
            .unwrap(),
            TarEntry::SubpathPresent
        );
        assert!(
            classify(
                b"repo-root/crates/core",
                TarEntryKind::Regular(Some(&subpath))
            )
            .is_err()
        );
        assert_eq!(
            classify(b"repo-root/crates/core/", TarEntryKind::Directory(&subpath)).unwrap(),
            TarEntry::SubpathPresent
        );
        assert_eq!(
            classify(
                b"repo-root/crates/core_ext/",
                TarEntryKind::Directory(&subpath)
            )
            .unwrap(),
            TarEntry::Outside
        );
        assert!(classify(b"repo-root/crates/core", TarEntryKind::Symlink(&subpath)).is_err());
        assert_eq!(
            classify(
                b"repo-root/crates/core/link",
                TarEntryKind::Symlink(&subpath)
            )
            .unwrap(),
            TarEntry::Outside
        );
        let deep_dir = format!(
            "repo-root/crates/core/{}/",
            vec!["d"; MAX_PATH_DEPTH + 2].join("/")
        );
        assert_eq!(
            classify(deep_dir.as_bytes(), TarEntryKind::Directory(&subpath)).unwrap(),
            TarEntry::SubpathPresent
        );
    }

    #[test]
    fn meter_state_transitions_and_overrun_latches_fail_closed() {
        use crate::core::policy::MAX_FILE_SIZE;

        let state = MeterState::new();
        let (state, cap) = state.read_limit(usize::MAX);
        let cap = cap.unwrap();
        let (state, res) = state.record(cap as u64);
        assert_eq!(res, Err(Overrun::Decompressed));
        assert_eq!(state.read_limit(1).1, Err(Overrun::Decompressed));
        assert_eq!(
            state.arm_header().read_limit(1).1,
            Err(Overrun::Decompressed)
        );
        assert!(matches!(
            Overrun::Decompressed.into_domain_error(),
            DomainError::InvalidMetadata(_)
        ));

        let armed = MeterState::new().arm_header();
        let (armed, res) = armed.record(MAX_ARCHIVE_HEADER_BYTES);
        assert_eq!(res, Ok(()));
        assert_eq!(armed.read_limit(1).1, Err(Overrun::Header));

        let budget = MeterState::new().arm_header().disarm_header();
        let (budget, res) = budget.record(MAX_ARCHIVE_BYTES - MAX_FILE_SIZE / 2);
        assert_eq!(res, Ok(()));
        let (budget, res) = budget.record(MAX_FILE_SIZE / 2);
        assert_eq!(res, Ok(()), "exact MAX_ARCHIVE_BYTES fits");
        assert_eq!(budget.check_sparse(0).1, Ok(()));
        assert_eq!(budget.check_sparse(1).1, Err(Overrun::Decompressed));
        assert_eq!(budget.record(1).1, Err(Overrun::Decompressed));
    }

    #[test]
    fn maps_tar_entry_types_to_kinds() {
        let sub = Subpath::new("crates/core").unwrap();
        assert!(matches!(
            TarEntryKind::from_entry_type(EntryType::Regular, None),
            Some(TarEntryKind::Regular(None))
        ));
        assert!(matches!(
            TarEntryKind::from_entry_type(EntryType::Continuous, None),
            Some(TarEntryKind::Regular(None))
        ));
        assert!(matches!(
            TarEntryKind::from_entry_type(EntryType::Regular, Some(&sub)),
            Some(TarEntryKind::Regular(Some(_)))
        ));
        assert!(matches!(
            TarEntryKind::from_entry_type(EntryType::Directory, Some(&sub)),
            Some(TarEntryKind::Directory(_))
        ));
        assert!(matches!(
            TarEntryKind::from_entry_type(EntryType::Symlink, Some(&sub)),
            Some(TarEntryKind::Symlink(_))
        ));
        for entry_type in [
            EntryType::Directory,
            EntryType::Symlink,
            EntryType::Link,
            EntryType::Char,
            EntryType::Block,
            EntryType::Fifo,
            EntryType::XHeader,
            EntryType::XGlobalHeader,
            EntryType::GNUSparse,
            EntryType::GNULongName,
            EntryType::GNULongLink,
        ] {
            assert_eq!(
                TarEntryKind::from_entry_type(entry_type, None),
                None,
                "{entry_type:?}"
            );
        }
    }
}
