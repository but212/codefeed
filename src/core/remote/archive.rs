//! Tar archive protocol rules: PAX revision parsing, path normalization, and byte-budget state.

use memchr::memchr;

use crate::core::error::DomainError;
use crate::core::path::{Candidate, Subpath, classify_segments};
use crate::core::policy::{
    ExcludePatterns, MAX_ARCHIVE_BYTES, MAX_ARCHIVE_HEADER_BYTES, MAX_PATH_BYTES,
};

/// Bytes of a PAX global header read for its `comment=<sha>` revision record.
pub(crate) const ARCHIVE_PAX_GLOBAL_BYTES: u64 = 1024;

const _: () = {
    // Padding (511) + three extension bodies, each a header block plus a full-length path, + final header.
    assert!(
        MAX_ARCHIVE_HEADER_BYTES
            >= 511 + 3 * (512 + MAX_PATH_BYTES as u64 + ARCHIVE_PAX_GLOBAL_BYTES) + 512
    );
    // One maximal record `NN comment=<64 hex>\n` (`parse_pax_comment` accepts 64-hex SHAs).
    assert!(ARCHIVE_PAX_GLOBAL_BYTES >= ("NN comment=".len() + 64 + 1) as u64);
};

/// Parses a 40- or 64-hex-character commit SHA from a `comment=<sha>` PAX record.
#[must_use]
pub(crate) fn parse_pax_comment(bytes: &[u8]) -> Option<String> {
    let is_sha = |s: &[u8]| matches!(s.len(), 40 | 64) && s.iter().all(|b| b.is_ascii_hexdigit());
    let extract_sha = |payload: &[u8]| {
        let comment = payload.strip_prefix(b"comment=")?.trim_ascii();
        is_sha(comment).then(|| comment.iter().map(|&b| b as char).collect())
    };
    let mut rest = bytes;
    let mut saw_framed = false;
    while !rest.is_empty() {
        let Some(sp) = memchr(b' ', rest) else {
            break;
        };
        let len_bytes = &rest[..sp];
        if len_bytes.is_empty() || !len_bytes.iter().all(u8::is_ascii_digit) {
            break;
        }
        saw_framed = true;
        let mut len = 0_usize;
        for &b in len_bytes {
            len = len.checked_mul(10)?.checked_add(usize::from(b - b'0'))?;
        }
        if len <= sp + 1 || len > rest.len() || rest[len - 1] != b'\n' {
            return None;
        }
        // Frames are scanned at the byte level: sibling records may carry non-UTF-8 payloads, and
        // only a candidate that actually begins with `comment=` is validated as ASCII hex.
        let payload = &rest[sp + 1..len - 1];
        if let Some(sha) = extract_sha(payload) {
            return Some(sha);
        }
        rest = &rest[len..];
    }
    if saw_framed {
        return None;
    }
    extract_sha(bytes.trim_ascii())
}

/// Archive entry kind probed when `--path` scoping is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScopedEntryKind {
    Regular,
    Directory,
    Symlink,
}

/// Classification scope for one tar entry, keeping directory/symlink probing exclusive to `--path`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TarEntryScope<'a> {
    /// Regular entry when `--path` scoping is inactive.
    Regular,
    /// Regular, directory, or symlink entry when `--path` scoping is active.
    Scoped {
        kind: ScopedEntryKind,
        subpath: &'a Subpath,
    },
}

/// Outcome of normalizing and classifying one tar entry path under `--path` scoping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TarEntry {
    /// Entry is a candidate file (`Valid` or `Unstorable`) inside `subpath`, proving it exists.
    Candidate(Candidate),
    /// Entry is an ignored/excluded file or directory at/beneath `subpath`, proving it exists.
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
    let mut segments = raw_bytes
        .split(|&b| b == b'/')
        .filter(|seg| !seg.is_empty() && *seg != b".");
    let Some(root) = segments.next() else {
        return Ok(None);
    };
    if root == b".." {
        return Err(DomainError::invalid_metadata(
            "Tar entry contains directory traversal (..)",
        ));
    }
    let mut reduced = Vec::new();
    for seg in segments {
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
    Ok((!reduced.is_empty()).then_some(reduced))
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

/// Normalizes and classifies a regular tar entry path when `--path` scoping is inactive.
///
/// Returns `Ok(None)` for ignored entries or the archive root itself, and `Err(DomainError)` on
/// root escape (`..` past root) or embedded NUL.
fn classify_regular_entry(
    raw_bytes: &[u8],
    exclude: &ExcludePatterns,
    max_path_depth: usize,
) -> Result<Option<Candidate>, DomainError> {
    let Some(reduced) = reduce_segments(raw_bytes)? else {
        return Ok(None);
    };
    classify_segments(reduced.into_iter(), exclude, max_path_depth)
}

/// Normalizes a raw tar entry path under `subpath` and classifies it by `kind`.
///
/// User exclusions and `max_path_depth` apply relative to `subpath` (for regular entries only).
/// Returns `Err(DomainError)` on root escape (`..` past root), NUL, or when `subpath` matches a
/// regular file or symlink entry.
fn classify_scoped_entry(
    raw_bytes: &[u8],
    kind: ScopedEntryKind,
    subpath: &Subpath,
    exclude: &ExcludePatterns,
    max_path_depth: usize,
) -> Result<TarEntry, DomainError> {
    let Some(reduced) = reduce_segments(raw_bytes)? else {
        return Ok(TarEntry::Outside);
    };
    // One prefix strip covers every kind: `..` outside `subpath` is `Outside`, and the remainder
    // (plus `kind`) decides the outcome.
    let Some(rest) = strip_subpath_prefix(&reduced, subpath) else {
        return Ok(TarEntry::Outside);
    };
    if rest.is_empty() && kind != ScopedEntryKind::Directory {
        return Err(DomainError::invalid_source("subpath is not a directory"));
    }
    match kind {
        ScopedEntryKind::Regular => Ok(
            match classify_segments(rest.iter().copied(), exclude, max_path_depth)? {
                Some(candidate) => TarEntry::Candidate(candidate),
                None => TarEntry::SubpathPresent,
            },
        ),
        ScopedEntryKind::Directory => Ok(TarEntry::SubpathPresent),
        ScopedEntryKind::Symlink => Ok(TarEntry::Outside),
    }
}

/// Normalizes and classifies one tar entry path for the given [`TarEntryScope`].
pub(crate) fn classify_tar_entry(
    raw_bytes: &[u8],
    scope: TarEntryScope<'_>,
    exclude: &ExcludePatterns,
    max_path_depth: usize,
) -> Result<TarEntry, DomainError> {
    match scope {
        TarEntryScope::Regular => {
            match classify_regular_entry(raw_bytes, exclude, max_path_depth)? {
                Some(candidate) => Ok(TarEntry::Candidate(candidate)),
                None => Ok(TarEntry::Outside),
            }
        }
        TarEntryScope::Scoped { kind, subpath } => {
            classify_scoped_entry(raw_bytes, kind, subpath, exclude, max_path_depth)
        }
    }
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

/// Active metering state (`total <= MAX_ARCHIVE_BYTES`) or a latched overrun (I-05).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MeterState(MeterInner);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MeterInner {
    /// Active stream metering within configured budgets.
    Active {
        /// Bytes left for the armed call, or `None` while disarmed (unmetered).
        header_remaining: Option<u64>,
        /// Decompressed bytes and reconstructed sparse holes charged so far.
        total: u64,
    },
    /// Latched policy overrun; all subsequent operations fail closed.
    Overrun(Overrun),
}

impl MeterState {
    /// Creates an initial disarmed metering state with zero charged bytes.
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self(MeterInner::Active {
            header_remaining: None,
            total: 0,
        })
    }

    /// Arms `MAX_ARCHIVE_HEADER_BYTES` while active; latched overruns remain unchanged.
    #[must_use]
    pub(crate) const fn arm_header(self) -> Self {
        match self.0 {
            MeterInner::Active { total, .. } => Self(MeterInner::Active {
                header_remaining: Some(MAX_ARCHIVE_HEADER_BYTES),
                total,
            }),
            MeterInner::Overrun(_) => self,
        }
    }

    /// Disarms the header budget while active; latched overruns remain unchanged.
    #[must_use]
    pub(crate) const fn disarm_header(self) -> Self {
        match self.0 {
            MeterInner::Active { total, .. } => Self(MeterInner::Active {
                header_remaining: None,
                total,
            }),
            MeterInner::Overrun(_) => self,
        }
    }

    /// Returns the latched [`Overrun`], if any.
    #[must_use]
    pub(crate) const fn overrun(self) -> Option<Overrun> {
        match self.0 {
            MeterInner::Overrun(overrun) => Some(overrun),
            MeterInner::Active { .. } => None,
        }
    }

    /// Returns active `(header_remaining, total)` or the latched [`Overrun`].
    const fn active(self) -> Result<(Option<u64>, u64), Overrun> {
        match self.0 {
            MeterInner::Active {
                header_remaining,
                total,
            } => Ok((header_remaining, total)),
            MeterInner::Overrun(overrun) => Err(overrun),
        }
    }

    /// Decompressed bytes and reconstructed sparse holes charged so far.
    pub(crate) const fn total(self) -> Result<u64, Overrun> {
        match self.0 {
            MeterInner::Active { total, .. } => Ok(total),
            MeterInner::Overrun(overrun) => Err(overrun),
        }
    }

    /// Largest read allowed now. Both budgets allow one byte past their limit, so an overrun is
    /// detected and latched by [`Self::record`] rather than mistaken for end of stream.
    pub(crate) fn read_limit(self, requested: usize) -> Result<usize, Overrun> {
        let (header_remaining, total) = self.active()?;
        let total_cap = (MAX_ARCHIVE_BYTES - total) + 1;
        let cap = match header_remaining {
            Some(remaining) => remaining.saturating_add(1).min(total_cap),
            None => total_cap,
        };
        Ok(usize::try_from(cap).map_or(requested, |c| c.min(requested)))
    }

    /// Returns active `(header_remaining, total)` if `bytes` fits, or latches `Overrun::Decompressed`.
    const fn check_decompressed_budget(
        self,
        bytes: u64,
    ) -> (Self, Result<(Option<u64>, u64), Overrun>) {
        match self.active() {
            Ok((_, total)) if bytes > MAX_ARCHIVE_BYTES - total => (
                Self(MeterInner::Overrun(Overrun::Decompressed)),
                Err(Overrun::Decompressed),
            ),
            Ok(active) => (self, Ok(active)),
            Err(overrun) => (self, Err(overrun)),
        }
    }

    /// Accounts for physical bytes read or sparse holes reconstructed.
    pub(crate) const fn record(self, read: u64) -> (Self, Result<(), Overrun>) {
        let (header_remaining, total) = match self.check_decompressed_budget(read) {
            (_, Ok(active)) => active,
            (next, Err(overrun)) => return (next, Err(overrun)),
        };
        let next_header = match header_remaining {
            Some(remaining) => match remaining.checked_sub(read) {
                Some(left) => Some(left),
                None => {
                    return (
                        Self(MeterInner::Overrun(Overrun::Header)),
                        Err(Overrun::Header),
                    );
                }
            },
            None => None,
        };
        (
            Self(MeterInner::Active {
                header_remaining: next_header,
                total: total + read,
            }),
            Ok(()),
        )
    }

    /// Checks whether a sparse entry of logical `size` fits within remaining decompressed budget.
    pub(crate) const fn check_sparse(self, size: u64) -> (Self, Result<(), Overrun>) {
        match self.check_decompressed_budget(size) {
            (next, Ok(_)) => (next, Ok(())),
            (next, Err(overrun)) => (next, Err(overrun)),
        }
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

        // A non-UTF-8 PAX record elsewhere in the stream must not void a later valid `comment=`
        // revision (frames are scanned at the byte level).
        let non_utf8_sibling =
            b"10 k=\xFF\xFEab\n52 comment=c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950\n";
        assert_eq!(
            parse_pax_comment(non_utf8_sibling),
            Some("c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950".into())
        );

        // Framed `comment=` values trim ASCII whitespace, matching the unframed fallback.
        let framed_padded = b"54 comment= c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950 \n";
        assert_eq!(
            parse_pax_comment(framed_padded),
            Some("c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950".into())
        );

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

        // A truncated length-prefixed record must not be accepted as a shorter SHA.
        let truncated = b"76 comment=0123456789abcdef0123456789abcdef01234567";
        assert_eq!(parse_pax_comment(truncated), None);

        // Embedded newlines inside another PAX keyword value must not spoof `comment=`.
        let spoofed = b"68 path=docs/notes\ncomment=0123456789abcdef0123456789abcdef01234567\n52 comment=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n";
        assert_eq!(
            parse_pax_comment(spoofed),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into())
        );

        // A framed stream without a valid `comment=` record does not fall back to line splitting.
        let framed_only_spoof =
            b"68 path=docs/notes\ncomment=0123456789abcdef0123456789abcdef01234567\n";
        assert_eq!(parse_pax_comment(framed_only_spoof), None);

        // Unframed input with extra lines must not spoof `comment=`.
        let unframed_multiline = b"foo\ncomment=0123456789abcdef0123456789abcdef01234567\n";
        assert_eq!(parse_pax_comment(unframed_multiline), None);
    }

    fn classify_regular(
        raw: &[u8],
        ex: &ExcludePatterns,
    ) -> Result<Option<Candidate>, DomainError> {
        classify_regular_entry(raw, ex, MAX_PATH_DEPTH)
    }

    #[test]
    fn normalizes_archive_entry_path_correctly() {
        let valid = |p: &str| Some(Candidate::Valid(normalized_path(p)));
        let exclude = ExcludePatterns::new(["build/", "/src/", "repo-root"]).unwrap();
        let exclude_cases: [(&[u8], Option<Candidate>); 4] = [
            (b"repo-root/build/x.txt", None),
            (b"repo-root/src/main.rs", None),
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
        let ok_cases: [(&[u8], Option<Candidate>); 19] = [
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
            (b"repo-root/src/../main.rs", valid("main.rs")),
            (b"repo-root/.hidden/../etc/passwd", valid("etc/passwd")),
            (b"repo-root/src/..", None),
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
        assert_eq!(classify_regular(b"./", &default_exclude).unwrap(), None);
        assert_eq!(classify_regular(b"./.", &default_exclude).unwrap(), None);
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
        let classify = |raw: &[u8], kind| {
            classify_scoped_entry(raw, kind, &subpath, &default_exclude, MAX_PATH_DEPTH)
        };
        assert_eq!(
            classify(
                b"repo-root/crates/core/src/lib.rs",
                ScopedEntryKind::Regular
            )
            .unwrap(),
            TarEntry::Candidate(Candidate::Valid(normalized_path("src/lib.rs")))
        );
        assert_eq!(
            classify(
                b"repo-root/crates/core_ext/src/lib.rs",
                ScopedEntryKind::Regular
            )
            .unwrap(),
            TarEntry::Outside
        );
        assert_eq!(
            classify(
                b"repo-root/crates/core/Cargo.lock",
                ScopedEntryKind::Regular
            )
            .unwrap(),
            TarEntry::SubpathPresent
        );
        assert!(classify(b"repo-root/crates/core", ScopedEntryKind::Regular).is_err());
        assert_eq!(
            classify(b"repo-root/crates/core/", ScopedEntryKind::Directory).unwrap(),
            TarEntry::SubpathPresent
        );
        assert_eq!(
            classify(b"repo-root/crates/core_ext/", ScopedEntryKind::Directory).unwrap(),
            TarEntry::Outside
        );
        assert!(classify(b"repo-root/crates/core", ScopedEntryKind::Symlink).is_err());
        assert_eq!(
            classify(b"repo-root/crates/core/link", ScopedEntryKind::Symlink).unwrap(),
            TarEntry::Outside
        );
        let deep_dir = format!(
            "repo-root/crates/core/{}/",
            vec!["d"; MAX_PATH_DEPTH + 2].join("/")
        );
        assert_eq!(
            classify(deep_dir.as_bytes(), ScopedEntryKind::Directory).unwrap(),
            TarEntry::SubpathPresent
        );
    }

    #[test]
    fn meter_state_transitions_and_overrun_latches_fail_closed() {
        use crate::core::policy::MAX_FILE_SIZE;

        let state = MeterState::new();
        let cap = state.read_limit(usize::MAX).unwrap();
        let (state, res) = state.record(cap as u64);
        assert_eq!(res, Err(Overrun::Decompressed));
        assert_eq!(state.read_limit(1), Err(Overrun::Decompressed));
        assert_eq!(state.arm_header().read_limit(1), Err(Overrun::Decompressed));
        assert!(matches!(
            Overrun::Decompressed.into_domain_error(),
            DomainError::InvalidMetadata(_)
        ));

        let armed = MeterState::new().arm_header();
        let (armed, res) = armed.record(MAX_ARCHIVE_HEADER_BYTES);
        assert_eq!(res, Ok(()));
        // The header budget is exhausted: a probe read is still permitted, and recording it latches
        // `Overrun::Header` (I-05), mirroring how the decompressed total detects its own overrun.
        assert_eq!(armed.read_limit(1), Ok(1));
        let (armed, res) = armed.record(1);
        assert_eq!(res, Err(Overrun::Header));
        assert_eq!(armed.overrun(), Some(Overrun::Header));

        let (over_header, res) = MeterState::new()
            .arm_header()
            .record(MAX_ARCHIVE_HEADER_BYTES + 1);
        assert_eq!(res, Err(Overrun::Header));
        assert_eq!(over_header.overrun(), Some(Overrun::Header));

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
    fn classify_tar_entry_dispatches_regular_and_scoped_scopes() {
        let exclude = ExcludePatterns::default();
        assert!(matches!(
            classify_tar_entry(
                b"repo-root/src/lib.rs",
                TarEntryScope::Regular,
                &exclude,
                MAX_PATH_DEPTH,
            )
            .unwrap(),
            TarEntry::Candidate(Candidate::Valid(_))
        ));
        assert_eq!(
            classify_tar_entry(
                b"repo-root/",
                TarEntryScope::Regular,
                &exclude,
                MAX_PATH_DEPTH,
            )
            .unwrap(),
            TarEntry::Outside
        );

        let subpath = Subpath::new("src").unwrap();
        assert_eq!(
            classify_tar_entry(
                b"repo-root/src/",
                TarEntryScope::Scoped {
                    kind: ScopedEntryKind::Directory,
                    subpath: &subpath,
                },
                &exclude,
                MAX_PATH_DEPTH,
            )
            .unwrap(),
            TarEntry::SubpathPresent
        );
    }
}
