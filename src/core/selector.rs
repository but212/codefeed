//! Candidate observation, budget accounting, and arena storage accumulation.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::iter::once;
use std::str;

use memchr::memchr;

use crate::core::error::DomainError;
use crate::core::path::{NormalizedPath, budget_dir_from_bytes};
use crate::core::policy::{
    MAX_FILE_COUNT, MAX_FILE_SIZE_USIZE, MAX_OUTPUT_SIZE, OVERFLOW_LARGEST_DIRECTORIES,
    OVERFLOW_LARGEST_FILES,
};

/// Raw files and metadata collected by the shell before digest rendering.
#[derive(Debug)]
#[cfg_attr(test, derive(Clone))]
#[must_use]
pub(crate) struct CollectionResult {
    pub(crate) label: String,
    pub(crate) revision: Option<String>,
    pub(crate) files: SortedFiles,
    pub(crate) skipped: usize,
}

/// POD indexing a file path and content slice in `Selector` / `SortedFiles` arenas.
///
/// Private to this module: a span carries no owner, so it is only resolved inside `Selector` or `SortedFiles`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileSpan {
    path_offset: usize,
    path_len: usize,
    content_offset: usize,
    content_len: usize,
}

impl FileSpan {
    fn path<'a>(&self, arena: &'a str) -> &'a str {
        &arena[self.path_offset..self.path_offset + self.path_len]
    }

    fn content<'a>(&self, arena: &'a str) -> &'a str {
        &arena[self.content_offset..self.content_offset + self.content_len]
    }
}

/// Zero-copy borrowed view into a file record stored within `Selector` or `SortedFiles`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileRecord<'a> {
    pub(crate) path: &'a str,
    pub(crate) content: &'a str,
}

/// Wrapper guaranteeing that stored files are sorted component-wise lexicographically by path
/// and that no stored path is a directory prefix of another.
#[derive(Debug)]
#[cfg_attr(test, derive(Clone))]
#[must_use]
pub(crate) struct SortedFiles {
    spans: Vec<FileSpan>,
    path_arena: String,
    content_arena: String,
}

impl SortedFiles {
    /// Sorts `spans` by path and rejects any path that is a directory prefix of another.
    fn new(
        mut spans: Vec<FileSpan>,
        path_arena: String,
        content_arena: String,
    ) -> Result<Self, DomainError> {
        spans.sort_by(|a, b| cmp_path(a.path(&path_arena), b.path(&path_arena)));
        check_no_file_directory_collision(&spans, &path_arena)?;
        Ok(Self {
            spans,
            path_arena,
            content_arena,
        })
    }

    #[must_use]
    pub(crate) const fn len(&self) -> usize {
        self.spans.len()
    }

    #[must_use]
    pub(crate) fn path_at(&self, index: usize) -> &str {
        self.spans[index].path(&self.path_arena)
    }

    #[must_use]
    pub(crate) const fn total_bytes(&self) -> usize {
        self.path_arena.len() + self.content_arena.len()
    }

    pub(crate) fn iter(&self) -> impl ExactSizeIterator<Item = FileRecord<'_>> {
        iter_records(&self.spans, &self.path_arena, &self.content_arena)
    }

    #[must_use]
    pub(crate) fn output_too_large_error(&self) -> DomainError {
        output_too_large_error(self.iter())
    }
}

fn iter_records<'a>(
    spans: &'a [FileSpan],
    path_arena: &'a str,
    content_arena: &'a str,
) -> impl ExactSizeIterator<Item = FileRecord<'a>> {
    spans.iter().map(move |span| FileRecord {
        path: span.path(path_arena),
        content: span.content(content_arena),
    })
}

fn output_too_large_error<'a>(files: impl IntoIterator<Item = FileRecord<'a>>) -> DomainError {
    DomainError::output_too_large(MAX_OUTPUT_SIZE, &largest_files(files))
}

/// Checks adjacent pairs only. If `p` is a directory prefix of some `p/…` path, the element right
/// after `p` in `cmp_path` order also starts with `p/`, so the first colliding pair is always adjacent.
fn check_no_file_directory_collision(
    spans: &[FileSpan],
    path_arena: &str,
) -> Result<(), DomainError> {
    let mut paths = spans.iter().map(|span| span.path(path_arena));
    let Some(mut previous) = paths.next() else {
        return Ok(());
    };
    for next in paths {
        if next
            .strip_prefix(previous)
            .is_some_and(|rest| rest.starts_with('/'))
        {
            return Err(DomainError::invalid_metadata(format!(
                "entry path is both a file and a directory: {previous}"
            )));
        }
        previous = next;
    }
    Ok(())
}

/// Compares two normalized slash-separated paths component-wise.
#[must_use]
fn cmp_path(a: &str, b: &str) -> Ordering {
    a.split('/').cmp(b.split('/'))
}

/// Selects up to `limit` entries with the largest counts, tie-breaking equal counts with `tie_break`.
///
/// Uses linear insertion into a sorted `Vec` (`O(N * limit)` worst case), assuming a small
/// diagnostic `limit` (such as overflow error reporting) rather than large-`K` selection.
#[must_use]
fn top_largest<'a>(
    entries: impl IntoIterator<Item = (&'a str, usize)>,
    limit: usize,
    tie_break: impl Fn(&str, &str) -> Ordering,
) -> Vec<(&'a str, usize)> {
    if limit == 0 {
        return Vec::new();
    }
    let cmp =
        |a: (&'a str, usize), b: (&'a str, usize)| b.1.cmp(&a.1).then_with(|| tie_break(a.0, b.0));
    let mut top: Vec<(&'a str, usize)> = Vec::with_capacity(limit);
    for item in entries {
        if top.len() == limit && cmp(top[limit - 1], item).is_le() {
            continue;
        }
        let pos = top.partition_point(|&existing| cmp(existing, item).is_le());
        if top.len() == limit {
            top.pop();
        }
        top.insert(pos, item);
    }
    top
}

/// Diagnostic ranking for digest size: selects up to `OVERFLOW_LARGEST_FILES` largest files.
///
/// Called only on output limit exceeded error paths to format error diagnostics.
/// Sorts by descending file size, tie-breaking by hierarchical path order (`cmp_path`).
#[must_use]
fn largest_files<'a>(files: impl IntoIterator<Item = FileRecord<'a>>) -> Vec<(&'a str, usize)> {
    top_largest(
        files.into_iter().map(|f| (f.path, f.content.len())),
        OVERFLOW_LARGEST_FILES,
        cmp_path,
    )
}

/// UTF-8 text predicate: NUL-free bytes within size limit, returning string slice.
fn classify_content(bytes: &[u8]) -> Option<&str> {
    if bytes.len() > MAX_FILE_SIZE_USIZE || memchr(0, bytes).is_some() {
        return None;
    }
    str::from_utf8(bytes).ok()
}

/// Diagnostic ranking for candidate count overflow: selects up to `OVERFLOW_LARGEST_DIRECTORIES`
/// top-level directories across all seen paths plus the overflowing candidate.
#[must_use]
fn largest_directories<'a>(
    seen_paths: &'a HashSet<Vec<u8>>,
    overflow_path: &'a [u8],
) -> Vec<(&'a str, usize)> {
    let mut dirs: HashMap<&'a str, usize> = HashMap::new();
    for path in seen_paths.iter().map(Vec::as_slice).chain([overflow_path]) {
        *dirs.entry(budget_dir_from_bytes(path)).or_default() += 1;
    }
    top_largest(dirs, OVERFLOW_LARGEST_DIRECTORIES, str::cmp)
}

/// Pure per-item selection and budget accounting. Owns no I/O; the shell feeds
/// candidates and reads the outcome through [`Selector::finish`].
#[derive(Debug)]
#[must_use]
pub(crate) struct Selector {
    spans: Vec<FileSpan>,
    path_arena: String,
    content_arena: String,
    seen_paths: HashSet<Vec<u8>>,
}

impl Selector {
    /// Creates a `Selector` with initial arena preallocations.
    pub(crate) fn new() -> Self {
        Self {
            spans: Vec::with_capacity(512),
            path_arena: String::with_capacity(16 * 1024),
            content_arena: String::with_capacity(256 * 1024),
            seen_paths: HashSet::with_capacity(512),
        }
    }

    fn check_candidate_limit(&self, path: &[u8]) -> Result<(), DomainError> {
        if self.seen_paths.len() >= MAX_FILE_COUNT {
            let dirs = largest_directories(&self.seen_paths, path);
            return Err(DomainError::candidate_limit_exceeded(MAX_FILE_COUNT, &dirs));
        }
        Ok(())
    }

    /// Checks a storable path before its body is available.
    pub(crate) fn admit_file(self, path: NormalizedPath) -> Result<PendingFile, DomainError> {
        self.check_candidate_limit(path.as_bytes())?;
        if self.seen_paths.contains(path.as_bytes()) {
            return Err(DomainError::invalid_metadata(format!(
                "duplicate entry path: {}",
                &*path
            )));
        }
        Ok(PendingFile {
            selector: self,
            path,
        })
    }

    /// Checks and records an unstorable path, which has no body to settle.
    pub(crate) fn admit_unstorable(mut self, path: Vec<u8>) -> Result<Self, DomainError> {
        self.check_candidate_limit(&path)?;
        if !self.seen_paths.insert(path) {
            return Err(DomainError::invalid_metadata(
                "duplicate entry path (unstorable)",
            ));
        }
        Ok(self)
    }

    fn push_file(mut self, path: &NormalizedPath, content: &str) -> Result<Self, DomainError> {
        let path: &str = path;
        let next_total = ((self.path_arena.len() + self.content_arena.len()) as u128)
            .saturating_add(path.len() as u128)
            .saturating_add(content.len() as u128);
        if next_total > u128::from(MAX_OUTPUT_SIZE) {
            let candidate = FileRecord { path, content };
            return Err(output_too_large_error(
                iter_records(&self.spans, &self.path_arena, &self.content_arena)
                    .chain(once(candidate)),
            ));
        }
        let path_offset = self.path_arena.len();
        let path_len = path.len();
        self.path_arena.push_str(path);

        let content_offset = self.content_arena.len();
        let content_len = content.len();
        self.content_arena.push_str(content);

        self.spans.push(FileSpan {
            path_offset,
            path_len,
            content_offset,
            content_len,
        });
        Ok(self)
    }

    /// Finalizes selection, sorting files lexicographically in-place, and returns a [`CollectionResult`].
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidMetadata`] when a stored path is a directory prefix of another stored path.
    pub(crate) fn finish(
        self,
        label: String,
        revision: Option<String>,
    ) -> Result<CollectionResult, DomainError> {
        let skipped = self.seen_paths.len() - self.spans.len();
        Ok(CollectionResult {
            label,
            revision,
            files: SortedFiles::new(self.spans, self.path_arena, self.content_arena)?,
            skipped,
        })
    }
}

/// Owns the selector until an admitted, unique file is settled with its body outcome.
#[must_use]
pub(crate) struct PendingFile {
    selector: Selector,
    path: NormalizedPath,
}

impl PendingFile {
    /// Stores bounded UTF-8 text, or records the path alone if its body was skipped.
    pub(crate) fn settle(self, bytes: Option<&[u8]>) -> Result<Selector, DomainError> {
        let Self { mut selector, path } = self;
        if let Some(bytes) = bytes
            && let Some(content) = classify_content(bytes)
        {
            selector = selector.push_file(&path, content)?;
        }
        selector.seen_paths.insert(path.into_bytes());
        Ok(selector)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::path::{Candidate, budget_dir_from_bytes};
    use crate::core::policy::{
        MAX_FILE_COUNT, MAX_FILE_SIZE_USIZE, MAX_OUTPUT_SIZE, MAX_OUTPUT_SIZE_USIZE,
        MAX_PATH_BYTES, OVERFLOW_LARGEST_FILES,
    };
    use crate::core::{classify_test_path, normalized_path};

    fn unstorable(bytes: &[u8]) -> Vec<u8> {
        match classify_test_path(bytes) {
            Candidate::Unstorable(path) => path,
            other => panic!("expected Unstorable path, got {other:?}"),
        }
    }

    fn observe(
        selector: Selector,
        candidate: Candidate<Option<Vec<u8>>>,
    ) -> Result<Selector, DomainError> {
        match candidate {
            Candidate::Unstorable(path) => selector.admit_unstorable(path),
            Candidate::Valid(path, bytes) => selector.admit_file(path)?.settle(bytes.as_deref()),
        }
    }

    #[test]
    fn candidate_overflow_includes_largest_directories_diagnostic()
    -> Result<(), Box<dyn std::error::Error>> {
        let vendor = MAX_FILE_COUNT * 4 / 5;
        let src = MAX_FILE_COUNT - vendor;
        let named_root = MAX_FILE_COUNT * 3 / 5;
        let root_files = MAX_FILE_COUNT - named_root;

        let cases: [(Vec<String>, &str, Vec<String>); 3] = [
            (
                (0..vendor)
                    .map(|index| format!("vendor/pkg_{index}.rs"))
                    .chain((0..src).map(|index| format!("src/file_{index}.rs")))
                    .collect(),
                "extra/one.rs",
                vec![
                    format!("repository contains more than {MAX_FILE_COUNT} files"),
                    "largest directories:".into(),
                    format!("vendor/ ({vendor} files)"),
                    format!("src/ ({src} files)"),
                ],
            ),
            (
                (0..MAX_FILE_COUNT)
                    .map(|i| format!("dir_{i:05}/file.rs"))
                    .collect(),
                "dir_00000/extra.rs",
                vec![
                    format!("repository contains more than {MAX_FILE_COUNT} files"),
                    "largest directories:".into(),
                    "- dir_00000/ (2 files)".into(),
                ],
            ),
            (
                (0..named_root)
                    .map(|index| format!("<root>/pkg_{index}.rs"))
                    .chain((0..root_files).map(|index| format!("f_{index}.rs")))
                    .collect(),
                "extra.rs",
                vec![
                    format!("\n  - <root>/ ({named_root} files)"),
                    // The `extra.rs` entry that overflows the budget is itself a root file.
                    format!("\n  - ./ ({} files)", root_files + 1),
                ],
            ),
        ];

        for (paths, overflow, expected) in cases {
            let mut selector = Selector::new();
            for path in &paths {
                selector = selector.admit_file(normalized_path(path))?.settle(None)?;
            }
            let Err(err) = selector.admit_file(normalized_path(overflow)) else {
                panic!("expected CandidateLimitExceeded for {overflow}");
            };
            let message = err.to_string();
            for snippet in &expected {
                assert!(
                    message.contains(snippet),
                    "missing {snippet:?} in {message}"
                );
            }
        }

        let head = "a".repeat(MAX_PATH_BYTES + 5);
        let mut selector = Selector::new();
        for index in 0..3 {
            selector = selector
                .admit_unstorable(unstorable(format!("{head}{index}/file.rs").as_bytes()))?;
        }
        assert_eq!(selector.seen_paths.len(), 3);
        let overflow_path = format!("{head}overflow/file.rs");
        let dirs = largest_directories(&selector.seen_paths, overflow_path.as_bytes());
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].1, 4);
        assert!(dirs[0].0.len() <= MAX_PATH_BYTES);

        for overflow in [
            text("overflow.txt"),
            Candidate::Unstorable(unstorable(b"dir/\xff")),
        ] {
            let mut selector = Selector::new();
            for i in 0..MAX_FILE_COUNT {
                selector = observe(selector, text(&format!("file_{i}.txt")))?;
            }
            let err = observe(selector, overflow).unwrap_err();
            assert!(matches!(err, DomainError::CandidateLimitExceeded(..)));
        }
        Ok(())
    }

    #[test]
    fn budget_dir_key_takes_the_first_segment_capped_at_a_char_boundary() {
        // `a` followed by two-byte `é` puts every character start at an odd offset, so byte
        // `MAX_PATH_BYTES` lands inside a character and the cut moves back one byte.
        let accented = format!("a{}", "é".repeat(MAX_PATH_BYTES));
        let accented_cut = format!("a{}", "é".repeat((MAX_PATH_BYTES - 2) / 2));
        let overlong = "a".repeat(MAX_PATH_BYTES + 10);

        let cases = [
            ("src/core/decide.rs".to_string(), "src/".to_string()),
            ("root_file.txt".to_string(), "./".to_string()),
            (String::new(), "./".to_string()),
            ("vendor/".to_string(), "vendor/".to_string()),
            ("<root>/x.rs".to_string(), "<root>/".to_string()),
            (format!("{overlong}/file.rs"), "a".repeat(MAX_PATH_BYTES)),
            (format!("{accented}/file.rs"), accented_cut),
        ];
        for (path, expected) in cases {
            assert_eq!(
                budget_dir_from_bytes(path.as_bytes()),
                expected,
                "{path:.40}"
            );
        }
        assert_eq!(
            budget_dir_from_bytes(format!("{}/file.rs", "é".repeat(MAX_PATH_BYTES)).as_bytes())
                .len(),
            MAX_PATH_BYTES
        );
    }

    fn file(path: &str, body: Option<Vec<u8>>) -> Candidate<Option<Vec<u8>>> {
        Candidate::Valid(normalized_path(path), body)
    }

    fn text(path: &str) -> Candidate<Option<Vec<u8>>> {
        file(path, Some(b"content".to_vec()))
    }

    #[test]
    fn output_overflow_includes_largest_files_diagnostic() -> Result<(), Box<dyn std::error::Error>>
    {
        let chunk = vec![b'x'; MAX_FILE_SIZE_USIZE];
        let mut selector = Selector::new();
        // Fill the output to one file short of its limit; the next file overflows it.
        for i in 0..MAX_OUTPUT_SIZE_USIZE / MAX_FILE_SIZE_USIZE - 1 {
            selector = observe(
                selector,
                file(&format!("file_{i:02}.txt"), Some(chunk.clone())),
            )?;
        }
        let err = observe(selector, file("overflow.txt", Some(chunk))).unwrap_err();
        let message = err.to_string();
        assert!(message.contains(&format!(
            "digest exceeds the {} MiB output limit",
            MAX_OUTPUT_SIZE / (1024 * 1024)
        )));
        assert!(message.contains("largest files:"));
        assert!(message.contains("file_00.txt"));
        Ok(())
    }

    #[test]
    fn observe_counts_candidates_by_content_outcome() -> Result<(), Box<dyn std::error::Error>> {
        type ObservationCase = (Candidate<Option<Vec<u8>>>, usize, usize);
        let valid =
            |path: &str, body: Option<Vec<u8>>| Candidate::Valid(normalized_path(path), body);
        let mut long_utf8 = vec![b'a'; 4095];
        long_utf8.extend_from_slice("€tail\n".as_bytes());
        let mut long_utf8_nul = vec![b'a'; 4095];
        long_utf8_nul.extend_from_slice("€\0tail\n".as_bytes());
        // (candidate, included, skipped)
        let cases: [ObservationCase; 10] = [
            (valid("a.txt", Some(b"hello".to_vec())), 1, 0),
            (valid("bin.bin", Some(vec![0, 1])), 0, 1),
            (valid("long_utf8.txt", Some(long_utf8)), 1, 0),
            (valid("long_utf8_nul.bin", Some(long_utf8_nul)), 0, 1),
            (valid("bad_utf8", Some(vec![0xff])), 0, 1),
            (
                valid("exact.txt", Some(vec![b'x'; MAX_FILE_SIZE_USIZE])),
                1,
                0,
            ),
            (
                valid("over.txt", Some(vec![b'x'; MAX_FILE_SIZE_USIZE + 1])),
                0,
                1,
            ),
            (valid("skipped.txt", None), 0, 1),
            (valid("empty.txt", Some(Vec::new())), 1, 0),
            (Candidate::Unstorable(unstorable(b"\xff")), 0, 1),
        ];
        for (candidate, included, skipped) in cases {
            let label = format!("{candidate:?}");
            let selector = observe(Selector::new(), candidate)?;
            let collection = selector.finish("test".into(), None)?;
            assert_eq!(collection.files.len(), included, "{label}");
            assert_eq!(collection.skipped, skipped, "{label}");
        }

        let empty = Selector::new().finish("test".into(), None)?;
        assert_eq!(empty.files.len(), 0);
        assert_eq!(empty.skipped, 0);

        let observations = [
            text("a.txt"),
            file("bin.bin", Some(b"\0".to_vec())),
            file("bad_utf8", Some(b"\xff".to_vec())),
            file("skipped.txt", None),
            Candidate::Unstorable(unstorable(b"dir/\xff")),
            file("empty.txt", Some(Vec::new())),
        ];
        let selector = observations
            .into_iter()
            .try_fold(Selector::new(), observe)?;
        let collection = selector.finish("test".into(), None)?;
        assert_eq!(collection.files.len(), 2);
        assert_eq!(collection.skipped, 4);
        Ok(())
    }

    #[test]
    fn observe_rejects_duplicate_paths_including_skipped() -> Result<(), DomainError> {
        let stored = || Some(b"x".to_vec());
        // A skipped candidate still names its path, so it collides with a stored one in either order.
        let cases = [
            (stored(), stored()),
            (stored(), None),
            (None, stored()),
            (None, None),
        ];
        for (first, second) in cases {
            let err = observe(Selector::new(), file("a.txt", first))
                .and_then(|selector| observe(selector, file("a.txt", second)))
                .unwrap_err();
            assert!(
                matches!(&err, DomainError::InvalidMetadata(msg) if msg == "duplicate entry path: a.txt")
            );
        }

        let unstorable_cand =
            || Candidate::<Option<Vec<u8>>>::Unstorable(unstorable(b"dir/\xff/file.rs"));
        let err = observe(Selector::new(), unstorable_cand())
            .and_then(|selector| observe(selector, unstorable_cand()))
            .unwrap_err();
        assert!(
            matches!(&err, DomainError::InvalidMetadata(msg) if msg == "duplicate entry path (unstorable)")
        );

        // I-02 / L2: exact raw bytes distinguish non-UTF-8 0xFF from valid UTF-8 U+FFFD.
        let selector = observe(
            Selector::new(),
            Candidate::<Option<Vec<u8>>>::Unstorable(unstorable(b"\xff.txt")),
        )?;
        let collection = observe(selector, file("\u{FFFD}.txt", Some(b"x".to_vec())))?
            .finish("test".into(), None)?;
        assert_eq!(collection.files.len(), 1);
        assert_eq!(collection.skipped, 1);

        // L2: distinct overlong unstorable paths sharing a `MAX_PATH_BYTES` prefix do not collide.
        let long = format!("{}/", "a".repeat(MAX_PATH_BYTES));
        let first = format!("{long}a");
        let second = format!("{long}b");
        let selector = observe(
            Selector::new(),
            Candidate::<Option<Vec<u8>>>::Unstorable(unstorable(first.as_bytes())),
        )?;
        let collection = observe(
            selector,
            Candidate::<Option<Vec<u8>>>::Unstorable(unstorable(second.as_bytes())),
        )?
        .finish("test".into(), None)?;
        assert_eq!(collection.files.len(), 0);
        assert_eq!(collection.skipped, 2);

        // I-01 applies only to stored `SortedFiles`, so a skipped file does not conflict with a nested stored file.
        for (first, second) in [
            (file("a", None), file("a/b", Some(b"nested".to_vec()))),
            (file("a/b", Some(b"nested".to_vec())), file("a", None)),
        ] {
            let selector = observe(Selector::new(), first)?;
            let collection = observe(selector, second)?.finish("test".into(), None)?;
            assert_eq!(collection.files.len(), 1);
            assert_eq!(collection.files.iter().next().unwrap().path, "a/b");
            assert_eq!(collection.skipped, 1);
        }
        Ok(())
    }

    #[test]
    fn largest_files_ranks_by_size_and_breaks_ties_by_cmp_path() {
        type LargestCase<'a> = (&'a [FileRecord<'a>], &'a [(&'a str, usize)]);
        let stability_files = [
            FileRecord {
                path: "f1.txt",
                content: "1",
            },
            FileRecord {
                path: "f2.txt",
                content: "22",
            },
            FileRecord {
                path: "f3.txt",
                content: "333",
            },
            FileRecord {
                path: "f4.txt",
                content: "4444",
            },
            FileRecord {
                path: "f5_a.txt",
                content: "55555",
            },
            FileRecord {
                path: "f5_b.txt",
                content: "55555",
            },
            FileRecord {
                path: "f6.txt",
                content: "666666",
            },
        ];
        let tie_files = [
            FileRecord {
                path: "src-test/b.rs",
                content: "same",
            },
            FileRecord {
                path: "src/a.rs",
                content: "same",
            },
            FileRecord {
                path: "z.rs",
                content: "same",
            },
            FileRecord {
                path: "a.rs",
                content: "same",
            },
        ];
        let cases: [LargestCase<'_>; 2] = [
            (
                &stability_files,
                &[
                    ("f6.txt", 6),
                    ("f5_a.txt", 5),
                    ("f5_b.txt", 5),
                    ("f4.txt", 4),
                    ("f3.txt", 3),
                    ("f2.txt", 2),
                    ("f1.txt", 1),
                ],
            ),
            (
                &tie_files,
                &[
                    ("a.rs", 4),
                    ("src/a.rs", 4),
                    ("src-test/b.rs", 4),
                    ("z.rs", 4),
                ],
            ),
        ];
        for (files, ranked) in cases {
            let expected: Vec<(&str, usize)> = ranked
                .iter()
                .copied()
                .take(OVERFLOW_LARGEST_FILES)
                .collect();
            assert_eq!(largest_files(files.iter().copied()), expected);
        }
    }

    #[test]
    fn file_storage_maintains_continuous_arena_and_zero_copy_views() -> Result<(), DomainError> {
        let selector = Selector::new()
            .push_file(&normalized_path("path/to/first.rs"), "pub fn first() {}")?
            .push_file(&normalized_path("second.txt"), "second content\n")?;
        let storage =
            SortedFiles::new(selector.spans, selector.path_arena, selector.content_arena)?;

        assert_eq!(storage.len(), 2);

        let mut iter = storage.iter();
        let rec1 = iter.next().expect("first record");
        assert_eq!(rec1.path, "path/to/first.rs");
        assert_eq!(rec1.content, "pub fn first() {}");

        let rec2 = iter.next().expect("second record");
        assert_eq!(rec2.path, "second.txt");
        assert_eq!(rec2.content, "second content\n");
        assert_eq!(iter.next(), None);

        let collected: Vec<FileRecord<'_>> = storage.iter().collect();
        assert_eq!(collected, vec![rec1, rec2]);

        let expected_bytes =
            rec1.path.len() + rec1.content.len() + rec2.path.len() + rec2.content.len();
        assert_eq!(storage.total_bytes(), expected_bytes);

        let reconstructed = collected
            .into_iter()
            .try_fold(Selector::new(), |acc, record| {
                acc.push_file(&normalized_path(record.path), record.content)
            })?;
        let reconstructed = SortedFiles::new(
            reconstructed.spans,
            reconstructed.path_arena,
            reconstructed.content_arena,
        )?;
        assert_eq!(
            reconstructed.iter().collect::<Vec<_>>(),
            storage.iter().collect::<Vec<_>>()
        );

        let sort_cases: [(&[&str], &[&str]); 2] = [
            (
                &["z/file.rs", "a/file.rs", "m/file.rs"],
                &["a/file.rs", "m/file.rs", "z/file.rs"],
            ),
            (
                &["src-test/b.rs", "src/a.rs"],
                &["src/a.rs", "src-test/b.rs"],
            ),
        ];
        for (pushed, expected) in sort_cases {
            let mut selector = Selector::new();
            for path in pushed {
                selector = selector.push_file(&normalized_path(path), "content")?;
            }
            let storage =
                SortedFiles::new(selector.spans, selector.path_arena, selector.content_arena)?;

            let paths: Vec<&str> = storage.iter().map(|f| f.path).collect();
            assert_eq!(paths, expected);
        }

        let files = sorted_from(&["z/file.rs", "a/file.rs", "m/file.rs"])?;
        assert_eq!(files.path_at(0), "a/file.rs");
        assert_eq!(files.path_at(1), "m/file.rs");
        assert_eq!(files.path_at(2), "z/file.rs");

        let err = files.output_too_large_error();
        assert!(matches!(
            &err,
            DomainError::OutputTooLarge(details) if details.limit == MAX_OUTPUT_SIZE
        ));
        Ok(())
    }

    #[test]
    fn cmp_path_orders_paths_by_component() {
        for (first, second) in [("a/z", "a+/x"), ("a", "a/z"), ("a/z/x", "a/z+/x")] {
            assert_eq!(cmp_path(first, second), Ordering::Less);
            assert_eq!(cmp_path(second, first), Ordering::Greater);
        }
        assert_eq!(cmp_path("a/é", "a/é"), Ordering::Equal);
    }

    fn sorted_from(paths: &[&str]) -> Result<SortedFiles, DomainError> {
        let mut selector = Selector::new();
        for path in paths {
            selector = selector.push_file(&normalized_path(path), "x")?;
        }
        SortedFiles::new(selector.spans, selector.path_arena, selector.content_arena)
    }

    #[test]
    fn top_largest_selects_and_truncates_across_boundary_sizes() {
        type Entry<'a> = (&'a str, usize);
        type TopCase<'a> = (&'a [Entry<'a>], usize, &'a [Entry<'a>]);
        let less = [("a", 1), ("b", 3)];
        let exact = [("a", 1), ("b", 3), ("c", 2)];
        let more = [("a", 1), ("b", 5), ("c", 2), ("d", 5), ("e", 3)];
        let tie_evict = [("m", 5), ("z", 5), ("a", 5), ("c", 5), ("b", 5)];
        let cases: [TopCase<'_>; 7] = [
            (&[], 0, &[]),
            (&more, 0, &[]),
            (&[], 3, &[]),
            (&less, 3, &[("b", 3), ("a", 1)]),
            (&exact, 3, &[("b", 3), ("c", 2), ("a", 1)]),
            (&more, 3, &[("b", 5), ("d", 5), ("e", 3)]),
            (&tie_evict, 2, &[("a", 5), ("b", 5)]),
        ];
        for (entries, limit, expected) in cases {
            let got = top_largest(entries.iter().copied(), limit, str::cmp);
            assert_eq!(got, expected, "limit={limit}");
        }

        let entries = [("src/", 4), ("src-test/", 4)];
        let by_component = |a: &str, b: &str| a.split('/').cmp(b.split('/'));

        // Byte order puts '-' (0x2D) before '/' (0x2F); component order has "src" < "src-test".
        assert_eq!(
            top_largest(entries, 2, str::cmp),
            [("src-test/", 4), ("src/", 4)]
        );
        assert_eq!(
            top_largest(entries, 2, by_component),
            [("src/", 4), ("src-test/", 4)]
        );
        assert_eq!(top_largest(entries, 1, str::cmp), [("src-test/", 4)]);
        assert_eq!(top_largest(entries, 1, by_component), [("src/", 4)]);
    }

    #[test]
    fn sorted_files_enforces_directory_prefix_freedom() {
        let cases: [(&[&str], bool); 6] = [
            (&["a", "a/b"], false),
            (&["a/b", "a"], false),
            (&["x/a", "x/a/b/c"], false),
            (&["a.txt", "a/b"], true),
            (&["a-b", "a/b"], true),
            (&["a", "ab/c"], true),
        ];
        for (paths, expected_ok) in cases {
            if expected_ok {
                assert!(sorted_from(paths).is_ok(), "{paths:?}");
            } else {
                let err = sorted_from(paths).unwrap_err();
                assert!(
                    matches!(&err, DomainError::InvalidMetadata(msg) if msg.starts_with("entry path is both a file and a directory")),
                    "{paths:?}: {err:?}"
                );
            }
        }
    }

    #[test]
    fn push_enforces_output_limit_at_boundary() {
        let path = normalized_path("big.txt");
        let fill = MAX_OUTPUT_SIZE_USIZE - path.len();
        let cases = [(fill, true), (fill + 1, false)];
        for (content_len, fits) in cases {
            let content = "x".repeat(content_len);
            match Selector::new().push_file(&path, &content) {
                Ok(selector) => {
                    assert!(fits, "content length {content_len} must be rejected");
                    assert_eq!(
                        selector.path_arena.len() + selector.content_arena.len(),
                        MAX_OUTPUT_SIZE_USIZE
                    );
                }
                Err(DomainError::OutputTooLarge(err)) => {
                    assert!(!fits, "content length {content_len} must fit");
                    assert_eq!(err.limit, MAX_OUTPUT_SIZE);
                    assert!(
                        err.largest.iter().any(|(p, _)| p == "big.txt"),
                        "rejected candidate must appear in diagnostics"
                    );
                }
                Err(other) => panic!("expected OutputTooLarge, got {other:?}"),
            }
        }
    }
}
