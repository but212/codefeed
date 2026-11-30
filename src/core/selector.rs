//! Candidate observation, budget accounting, and storage accumulation.

use std::collections::{HashMap, HashSet};

use memchr::memchr;

use crate::core::error::{DomainError, top_largest};
use crate::core::model::CollectionResult;
use crate::core::path::{BudgetDirKey, NormalizedPath, UnstorablePath};
use crate::core::policy::{MAX_FILE_COUNT, MAX_FILE_SIZE_USIZE, OVERFLOW_LARGEST_DIRECTORIES};
use crate::core::storage::{FileStorage, SortedFiles};

/// UTF-8 text predicate: NUL-free bytes within size limit, returning string slice.
fn classify_content(bytes: &[u8]) -> Option<&str> {
    if bytes.len() > MAX_FILE_SIZE_USIZE || memchr(0, bytes).is_some() {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

/// Pure per-item selection and budget accounting. Owns no I/O; the shell feeds
/// candidates and reads the outcome through [`Selector::finish`].
#[derive(Debug)]
#[must_use]
pub(crate) struct Selector {
    storage: FileStorage,
    count: usize,
    dirs: HashMap<String, usize>,
    seen_paths: HashSet<Vec<u8>>,
}

impl Selector {
    /// Creates a `Selector` with initial arena preallocations.
    pub(crate) fn new() -> Self {
        Self {
            storage: FileStorage::new(),
            count: 0,
            dirs: HashMap::with_capacity(32),
            seen_paths: HashSet::with_capacity(512),
        }
    }

    fn record_candidate(mut self, dir: BudgetDirKey<'_>) -> Result<Self, DomainError> {
        self.count += 1;
        let key = dir.as_str();
        if let Some(count) = self.dirs.get_mut(key) {
            *count += 1;
        } else {
            self.dirs.insert(key.to_owned(), 1);
        }

        if self.count > MAX_FILE_COUNT {
            let dirs = top_largest(
                self.dirs.iter().map(|(dir, &count)| (dir.as_str(), count)),
                OVERFLOW_LARGEST_DIRECTORIES,
                str::cmp,
            );
            return Err(DomainError::candidate_limit_exceeded(MAX_FILE_COUNT, &dirs));
        }
        Ok(self)
    }

    /// Charges and checks a storable path before its body is available.
    pub(crate) fn admit_file(self, path: NormalizedPath) -> Result<PendingFile, DomainError> {
        let this = self.record_candidate(path.budget_dir())?;
        if this.seen_paths.contains(path.as_bytes()) {
            return Err(DomainError::invalid_metadata(format!(
                "duplicate entry path: {}",
                &*path
            )));
        }
        Ok(PendingFile {
            selector: this,
            path,
        })
    }

    /// Charges and records an unstorable path, which has no body to settle.
    pub(crate) fn admit_unstorable(self, path: UnstorablePath) -> Result<Self, DomainError> {
        let mut this = self.record_candidate(path.budget_dir())?;
        if !this.seen_paths.insert(path.into_identity()) {
            return Err(DomainError::invalid_metadata(
                "duplicate entry path (unstorable)",
            ));
        }
        Ok(this)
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
        let skipped = self.count - self.storage.len();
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
                selector = selector.record_candidate(BudgetDirKey::from_raw(path))?;
            }
            let message = selector
                .record_candidate(BudgetDirKey::from_raw(overflow))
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
                BudgetDirKey::from_raw(&path).as_str(),
                expected,
                "{path:.40}"
            );
        }
        assert_eq!(
            BudgetDirKey::from_raw(&format!("{}/file.rs", "é".repeat(MAX_PATH_BYTES)))
                .as_str()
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
            selector = selector
                .record_candidate(BudgetDirKey::from_raw(&format!("{head}{index}/file.rs")))?;
        }
        assert_eq!(selector.count, 3);
        assert_eq!(selector.dirs.len(), 1);
        assert_eq!(selector.dirs.values().copied().next(), Some(3));
        assert!(selector.dirs.keys().all(|k| k.len() <= MAX_PATH_BYTES));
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
            assert_eq!(selector.count, 1, "{label}");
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
}
