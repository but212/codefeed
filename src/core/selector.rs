//! Candidate observation, budget accounting, and arena storage accumulation.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::iter::once;

use memchr::memchr;

use crate::core::error::DomainError;
use crate::core::path::{NormalizedPath, UnstorablePath, budget_dir_from_bytes};
use crate::core::policy::{
    MAX_FILE_COUNT, MAX_FILE_SIZE_USIZE, MAX_OUTPUT_SIZE, MAX_OUTPUT_SIZE_USIZE,
    OVERFLOW_LARGEST_DIRECTORIES, OVERFLOW_LARGEST_FILES,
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

/// 16-byte POD indexing a file path and content slice in `FileStorage`.
///
/// Private to this module: a span carries no owner, so it is only resolved inside `FileStorage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileSpan {
    path_offset: u32,
    path_len: u32,
    content_offset: u32,
    content_len: u32,
}

const _: () = assert!(core::mem::size_of::<FileSpan>() == 16);

impl FileSpan {
    fn path<'a>(&self, arena: &'a str) -> &'a str {
        arena_slice(arena, self.path_offset, self.path_len)
    }

    fn content<'a>(&self, arena: &'a str) -> &'a str {
        arena_slice(arena, self.content_offset, self.content_len)
    }
}

#[must_use]
fn arena_slice(arena: &str, offset: u32, len: u32) -> &str {
    let start = offset as usize;
    &arena[start..start + len as usize]
}

/// Zero-copy borrowed view into a file record stored within `FileStorage`.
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
pub(crate) struct SortedFiles(FileStorage);

impl SortedFiles {
    /// Sorts `storage` by path and rejects any path that is a directory prefix of another.
    fn new(mut storage: FileStorage) -> Result<Self, DomainError> {
        let path_arena = &storage.path_arena;
        storage
            .spans
            .sort_by(|a, b| cmp_path(a.path(path_arena), b.path(path_arena)));
        check_no_file_directory_collision(&storage)?;
        Ok(Self(storage))
    }

    #[cfg(test)]
    pub(crate) fn from_file_records<'a>(
        records: impl IntoIterator<Item = FileRecord<'a>>,
    ) -> Result<Self, DomainError> {
        let storage: FileStorage = records.into_iter().collect();
        Self::new(storage)
    }

    #[must_use]
    pub(crate) const fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub(crate) fn path_at(&self, index: usize) -> &str {
        self.0.spans[index].path(&self.0.path_arena)
    }

    #[must_use]
    pub(crate) const fn total_bytes(&self) -> usize {
        self.0.total_bytes()
    }

    pub(crate) fn iter(&self) -> impl ExactSizeIterator<Item = FileRecord<'_>> {
        self.0.iter()
    }

    #[must_use]
    pub(crate) fn output_too_large_error(&self) -> DomainError {
        DomainError::output_too_large(MAX_OUTPUT_SIZE, &largest_files(self.0.iter()))
    }
}

/// Checks adjacent pairs only. If `p` is a directory prefix of some `p/…` path, the element right
/// after `p` in `cmp_path` order also starts with `p/`, so the first colliding pair is always adjacent.
fn check_no_file_directory_collision(sorted: &FileStorage) -> Result<(), DomainError> {
    let mut paths = sorted.iter().map(|record| record.path);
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

/// Continuous arena storage for file paths and contents.
/// Eliminates per-file heap allocations by storing entries linearly alongside 16-byte `FileSpan`s;
/// [`SortedFiles`] sorts only `spans` without repacking the arena buffers.
#[derive(Debug)]
#[cfg_attr(test, derive(Clone, PartialEq, Eq))]
struct FileStorage {
    spans: Vec<FileSpan>,
    path_arena: String,
    content_arena: String,
}

impl FileStorage {
    fn new() -> Self {
        Self {
            spans: Vec::with_capacity(512),
            path_arena: String::with_capacity(16 * 1024),
            content_arena: String::with_capacity(256 * 1024),
        }
    }

    #[must_use]
    const fn len(&self) -> usize {
        self.spans.len()
    }

    #[must_use]
    const fn total_bytes(&self) -> usize {
        self.path_arena.len() + self.content_arena.len()
    }

    fn push(mut self, path: &NormalizedPath, content: &str) -> Result<Self, DomainError> {
        let path: &str = path;
        if self.total_bytes() + path.len() + content.len() > MAX_OUTPUT_SIZE_USIZE {
            let candidate = FileRecord { path, content };
            return Err(DomainError::output_too_large(
                MAX_OUTPUT_SIZE,
                &largest_files(self.iter().chain(once(candidate))),
            ));
        }
        // Accepted total is at most `MAX_OUTPUT_SIZE`, which `policy` asserts is `<= u32::MAX`,
        // so every arena offset and length below fits in `u32`.
        let path_offset = arena_u32(self.path_arena.len());
        let path_len = arena_u32(path.len());
        self.path_arena.push_str(path);

        let content_offset = arena_u32(self.content_arena.len());
        let content_len = arena_u32(content.len());
        self.content_arena.push_str(content);

        let span = FileSpan {
            path_offset,
            path_len,
            content_offset,
            content_len,
        };
        self.spans.push(span);
        Ok(self)
    }

    fn iter(&self) -> impl ExactSizeIterator<Item = FileRecord<'_>> {
        self.spans.iter().map(move |span| FileRecord {
            path: span.path(&self.path_arena),
            content: span.content(&self.content_arena),
        })
    }
}

fn arena_u32(value: usize) -> u32 {
    u32::try_from(value).expect("invariant: arena bounded by MAX_OUTPUT_SIZE")
}

#[cfg(test)]
impl<'a> FromIterator<FileRecord<'a>> for FileStorage {
    fn from_iter<T: IntoIterator<Item = FileRecord<'a>>>(iter: T) -> Self {
        iter.into_iter().fold(Self::new(), |storage, record| {
            storage
                .push(&NormalizedPath::from(record.path), record.content)
                .expect("test fixture fits the output limit")
        })
    }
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
    std::str::from_utf8(bytes).ok()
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
    storage: FileStorage,
    seen_paths: HashSet<Vec<u8>>,
}

impl Selector {
    /// Creates a `Selector` with initial arena preallocations.
    pub(crate) fn new() -> Self {
        Self {
            storage: FileStorage::new(),
            seen_paths: HashSet::with_capacity(512),
        }
    }

    fn check_candidate_limit(&self, path: &[u8]) -> Result<(), DomainError> {
        if self.seen_paths.len() == MAX_FILE_COUNT {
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
    pub(crate) fn admit_unstorable(mut self, path: UnstorablePath) -> Result<Self, DomainError> {
        self.check_candidate_limit(path.as_bytes())?;
        if !self.seen_paths.insert(path.into_identity()) {
            return Err(DomainError::invalid_metadata(
                "duplicate entry path (unstorable)",
            ));
        }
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
        let skipped = self.seen_paths.len() - self.storage.len();
        Ok(CollectionResult {
            label,
            revision,
            files: SortedFiles::new(self.storage)?,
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
            selector.storage = selector.storage.push(&path, content)?;
        }
        selector.seen_paths.insert(path.into_bytes());
        Ok(selector)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::path::Candidate;
    use crate::core::policy::{MAX_OUTPUT_SIZE, MAX_OUTPUT_SIZE_USIZE, MAX_PATH_BYTES};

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
                selector = selector.admit_unstorable(UnstorablePath::from(path.as_bytes()))?;
            }
            let message = selector
                .admit_unstorable(UnstorablePath::from(overflow.as_bytes()))
                .unwrap_err()
                .to_string();
            for snippet in &expected {
                assert!(
                    message.contains(snippet),
                    "missing {snippet:?} in {message}"
                );
            }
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

    #[test]
    fn candidate_budget_merges_overlong_directories_sharing_capped_prefix()
    -> Result<(), DomainError> {
        let head = "a".repeat(MAX_PATH_BYTES + 5);
        let mut selector = Selector::new();
        for index in 0..3 {
            selector = selector.admit_unstorable(UnstorablePath::from(
                format!("{head}{index}/file.rs").as_bytes(),
            ))?;
        }
        assert_eq!(selector.seen_paths.len(), 3);
        let overflow_path = format!("{head}overflow/file.rs");
        let dirs = largest_directories(&selector.seen_paths, overflow_path.as_bytes());
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].1, 4);
        assert!(dirs[0].0.len() <= MAX_PATH_BYTES);
        Ok(())
    }

    #[test]
    fn classify_content_detects_binary_nul_anywhere() {
        let mut bin = vec![b'a'; 1024];
        bin[12] = 0;
        assert_eq!(classify_content(&bin), None);

        let mut bin_tail = vec![b'b'; 5000];
        bin_tail[4500] = 0;
        assert_eq!(classify_content(&bin_tail), None);

        let mut bytes = vec![b'a'; 4095];
        bytes.extend_from_slice("€tail\n".as_bytes());
        let res = classify_content(&bytes);
        assert!(matches!(res, Some(content) if content.ends_with("€tail\n")));

        let mut bytes_with_nul = vec![b'a'; 4095];
        bytes_with_nul.extend_from_slice("€\0tail\n".as_bytes());
        assert_eq!(classify_content(&bytes_with_nul), None);
    }

    fn file(path: &str, body: Option<Vec<u8>>) -> Candidate<Option<Vec<u8>>> {
        Candidate::Valid(path.into(), body)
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
    fn observe_enforces_candidate_budget_for_storable_and_unstorable() -> Result<(), DomainError> {
        for overflow in [
            text("overflow.txt"),
            Candidate::Unstorable(b"dir/\xff".as_slice().into()),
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
    fn observe_counts_candidates_by_content_outcome() -> Result<(), Box<dyn std::error::Error>> {
        type ObservationCase = (Candidate<Option<Vec<u8>>>, usize, usize);
        let valid = |path: &str, body: Option<Vec<u8>>| Candidate::Valid(path.into(), body);
        // (candidate, included, skipped)
        let cases: [ObservationCase; 8] = [
            (valid("a.txt", Some(b"hello".to_vec())), 1, 0),
            (valid("bin.bin", Some(vec![0, 1])), 0, 1),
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
            (Candidate::Unstorable(b"\xff".as_slice().into()), 0, 1),
        ];
        for (candidate, included, skipped) in cases {
            let label = format!("{candidate:?}");
            let selector = observe(Selector::new(), candidate)?;
            let collection = selector.finish("test".into(), None)?;
            assert_eq!(collection.files.len(), included, "{label}");
            assert_eq!(collection.skipped, skipped, "{label}");
        }
        Ok(())
    }

    #[test]
    fn finish_counts_skipped_across_mixed_observations() -> Result<(), DomainError> {
        let empty = Selector::new().finish("test".into(), None)?;
        assert_eq!(empty.files.len(), 0);
        assert_eq!(empty.skipped, 0);

        let observations = [
            text("a.txt"),
            file("bin.bin", Some(b"\0".to_vec())),
            file("bad_utf8", Some(b"\xff".to_vec())),
            file("skipped.txt", None),
            Candidate::Unstorable(b"dir/\xff".as_slice().into()),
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
    fn observe_rejects_duplicate_paths_including_skipped() {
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

        let unstorable =
            || Candidate::<Option<Vec<u8>>>::Unstorable(b"dir/\xff/file.rs".as_slice().into());
        let err = observe(Selector::new(), unstorable())
            .and_then(|selector| observe(selector, unstorable()))
            .unwrap_err();
        assert!(
            matches!(&err, DomainError::InvalidMetadata(msg) if msg == "duplicate entry path (unstorable)")
        );
    }

    #[test]
    fn unstorable_and_skipped_paths_preserve_raw_byte_identity_and_prefix_rules()
    -> Result<(), DomainError> {
        // I-09 / L2: exact raw bytes distinguish non-UTF-8 0xFF from valid UTF-8 U+FFFD.
        let selector = observe(
            Selector::new(),
            Candidate::<Option<Vec<u8>>>::Unstorable(b"\xff.txt".as_slice().into()),
        )?;
        let collection = observe(selector, file("\u{FFFD}.txt", Some(b"x".to_vec())))?
            .finish("test".into(), None)?;
        assert_eq!(collection.files.len(), 1);
        assert_eq!(collection.skipped, 1);

        // L2: distinct overlong unstorable paths sharing a `MAX_PATH_BYTES` prefix do not collide.
        let long = "a/".repeat(MAX_PATH_BYTES / 2 + 1);
        let first = format!("{long}a");
        let second = format!("{long}b");
        let selector = observe(
            Selector::new(),
            Candidate::<Option<Vec<u8>>>::Unstorable(first.as_bytes().into()),
        )?;
        let collection = observe(
            selector,
            Candidate::<Option<Vec<u8>>>::Unstorable(second.as_bytes().into()),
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
        let storage = FileStorage::new()
            .push(
                &NormalizedPath::from("path/to/first.rs"),
                "pub fn first() {}",
            )?
            .push(&NormalizedPath::from("second.txt"), "second content\n")?;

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

        let reconstructed: FileStorage = collected.into_iter().collect();
        assert_eq!(reconstructed, storage);
        Ok(())
    }

    #[test]
    fn file_storage_sorts_by_path_in_place() -> Result<(), DomainError> {
        let cases: [(&[&str], &[&str]); 2] = [
            (
                &["z/file.rs", "a/file.rs", "m/file.rs"],
                &["a/file.rs", "m/file.rs", "z/file.rs"],
            ),
            (
                &["src-test/b.rs", "src/a.rs"],
                &["src/a.rs", "src-test/b.rs"],
            ),
        ];
        for (pushed, expected) in cases {
            let mut storage = FileStorage::new();
            for path in pushed {
                storage = storage.push(&NormalizedPath::from(*path), "content")?;
            }
            let storage = SortedFiles::new(storage)?;

            let paths: Vec<&str> = storage.iter().map(|f| f.path).collect();
            assert_eq!(paths, expected);
        }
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
        SortedFiles::from_file_records(paths.iter().map(|&path| FileRecord { path, content: "x" }))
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
    }

    #[test]
    fn top_largest_uses_caller_tie_break() {
        let entries = [("src/", 4), ("src-test/", 4)];
        let by_component = |a: &str, b: &str| a.split('/').cmp(b.split('/'));

        // Byte order puts '-' (0x2D) before '/' (0x2F); component order has "src" < "src-test".
        let by_byte = top_largest(entries, 2, str::cmp);
        assert_eq!(by_byte, [("src-test/", 4), ("src/", 4)]);
        let by_comp = top_largest(entries, 2, by_component);
        assert_eq!(by_comp, [("src/", 4), ("src-test/", 4)]);
        assert_eq!(top_largest(entries, 1, str::cmp), [("src-test/", 4)]);
        assert_eq!(top_largest(entries, 1, by_component), [("src/", 4)]);
    }

    #[test]
    fn sorted_files_path_at_and_output_too_large_error() -> Result<(), DomainError> {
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
        let path = NormalizedPath::from("big.txt");
        let fill = MAX_OUTPUT_SIZE_USIZE - path.len();
        let cases = [(fill, true), (fill + 1, false)];
        for (content_len, fits) in cases {
            let content = "x".repeat(content_len);
            match FileStorage::new().push(&path, &content) {
                Ok(storage) => {
                    assert!(fits, "content length {content_len} must be rejected");
                    assert_eq!(storage.total_bytes(), MAX_OUTPUT_SIZE_USIZE);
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
