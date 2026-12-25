//! Candidate observation, budget accounting, and sorted collection accumulation.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::iter::once;
use std::ops::Deref;
use std::str;

use memchr::memchr;

use crate::core::error::DomainError;
use crate::core::path::{NormalizedPath, Subpath};
use crate::core::policy::Limits;

/// Largest files listed by the `MAX_OUTPUT_SIZE` overflow diagnostic.
const OVERFLOW_LARGEST_FILES: usize = 5;
/// Largest directories listed by the `MAX_FILE_COUNT` overflow diagnostic.
const OVERFLOW_LARGEST_DIRS: usize = 3;

const _: () = {
    assert!(OVERFLOW_LARGEST_FILES > 0);
    assert!(OVERFLOW_LARGEST_DIRS > 0);
};

/// Raw files and metadata collected by the shell before digest rendering.
#[derive(Debug)]
#[must_use]
pub(crate) struct Collection {
    label: String,
    revision: Option<String>,
    subpath: Option<Subpath>,
    files: Vec<(NormalizedPath, String)>,
    stored_bytes: usize,
    skipped: usize,
}

impl Collection {
    #[must_use]
    pub(crate) fn label(&self) -> &str {
        &self.label
    }

    #[must_use]
    pub(crate) fn revision(&self) -> Option<&str> {
        self.revision.as_deref()
    }

    #[must_use]
    pub(crate) const fn subpath(&self) -> Option<&Subpath> {
        self.subpath.as_ref()
    }

    #[must_use]
    pub(crate) const fn len(&self) -> usize {
        self.files.len()
    }

    #[must_use]
    pub(crate) fn path_at(&self, index: usize) -> &str {
        &self.files[index].0
    }

    #[must_use]
    pub(crate) const fn total_bytes(&self) -> usize {
        self.stored_bytes
    }

    pub(crate) fn iter(&self) -> impl ExactSizeIterator<Item = FileRecord<'_>> {
        self.files
            .iter()
            .map(|(path, content)| FileRecord { path, content })
    }

    #[must_use]
    pub(crate) const fn skipped(&self) -> usize {
        self.skipped
    }
}

/// Zero-copy borrowed view into a file record stored within `Selector` or `Collection`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileRecord<'a> {
    pub(crate) path: &'a str,
    pub(crate) content: &'a str,
}

#[must_use]
pub(super) fn output_too_large_error<'a>(
    max_output_size: u64,
    files: impl IntoIterator<Item = FileRecord<'a>>,
) -> DomainError {
    let largest = top_largest(
        files
            .into_iter()
            .map(|f| (f.path, f.path.len() + f.content.len())),
        OVERFLOW_LARGEST_FILES,
    );
    DomainError::output_too_large(max_output_size, &largest)
}

/// Checks adjacent pairs only. If `p` is a directory prefix of some `p/…` path, the element right
/// after `p` in `cmp_path` order also starts with `p/`, so the first colliding pair is always adjacent.
fn ensure_prefix_free(files: &[(NormalizedPath, String)]) -> Result<(), DomainError> {
    for pair in files.windows(2) {
        let (previous, next) = (&*pair[0].0, &*pair[1].0);
        if next
            .strip_prefix(previous)
            .is_some_and(|rest| rest.starts_with('/'))
        {
            return Err(DomainError::invalid_metadata(format!(
                "entry path is both a file and a directory: {previous}"
            )));
        }
    }
    Ok(())
}

/// Compares two normalized slash-separated paths component-wise.
#[must_use]
fn cmp_path(a: &str, b: &str) -> Ordering {
    a.split('/').cmp(b.split('/'))
}

/// Selects up to `limit` entries with the largest counts, tie-breaking equal counts with [`cmp_path`].
#[must_use]
fn top_largest<'a>(
    entries: impl IntoIterator<Item = (&'a str, usize)>,
    limit: usize,
) -> Vec<(&'a str, usize)> {
    if limit == 0 {
        return Vec::new();
    }
    let cmp =
        |a: &(&'a str, usize), b: &(&'a str, usize)| b.1.cmp(&a.1).then_with(|| cmp_path(a.0, b.0));
    let mut top: Vec<(&'a str, usize)> = Vec::with_capacity(limit);
    for item in entries {
        if top.len() == limit && cmp(&item, &top[limit - 1]).is_ge() {
            continue;
        }
        let pos = top.partition_point(|existing| cmp(existing, &item).is_le());
        if top.len() == limit {
            top.pop();
        }
        top.insert(pos, item);
    }
    top
}

/// Owned buffer guaranteed NUL-free by construction; every appended chunk is scanned once.
#[derive(Debug)]
pub(crate) struct NulFreeBuf(Vec<u8>);

impl NulFreeBuf {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self(Vec::new())
    }

    /// Appends `chunk` if it contains no NUL byte, consuming and discarding the buffer otherwise.
    #[must_use]
    pub(crate) fn push_checked(mut self, chunk: &[u8]) -> Option<Self> {
        if memchr(0, chunk).is_some() {
            return None;
        }
        self.0.extend_from_slice(chunk);
        Some(self)
    }
}

/// Diagnostic ranking for candidate count overflow: selects up to `OVERFLOW_LARGEST_DIRS`
/// top-level directories across all seen storable paths plus the overflowing candidate,
/// tie-breaking equal counts with the same component-wise order as [`cmp_path`].
#[must_use]
fn largest_dirs<'a>(
    seen_paths: impl IntoIterator<Item = &'a str>,
    overflow_path: &'a str,
) -> Vec<(&'a str, usize)> {
    let mut dirs: HashMap<&'a str, usize> = HashMap::new();
    for path in seen_paths.into_iter().chain(once(overflow_path)) {
        let key = path.find('/').map_or("./", |slash| &path[..=slash]);
        *dirs.entry(key).or_default() += 1;
    }
    top_largest(dirs, OVERFLOW_LARGEST_DIRS)
}

/// Pure per-item selection and budget accounting. Owns no I/O; the shell feeds
/// candidates and reads the outcome through [`Selector::finish`].
#[derive(Debug)]
#[must_use]
pub(crate) struct Selector {
    /// Observed storable paths mapped to `Some(content)` when stored or `None` when skipped.
    entries: HashMap<NormalizedPath, Option<String>>,
    stored_bytes: usize,
    unstorable_skipped: usize,
    limits: Limits,
}

impl Selector {
    /// Creates a `Selector` with the given `limits`, sizing initial allocations for
    /// the storable candidate budget.
    pub(crate) fn with_limits(limits: Limits) -> Self {
        let capacity = limits.max_file_count.min(512);
        Self {
            entries: HashMap::with_capacity(capacity),
            stored_bytes: 0,
            unstorable_skipped: 0,
            limits,
        }
    }

    /// Checks a storable path before its body is available.
    pub(crate) fn admit(self, path: NormalizedPath) -> Result<PendingFile, DomainError> {
        if self.entries.contains_key(&path) {
            return Err(DomainError::invalid_metadata(format!(
                "duplicate entry path: {}",
                &*path
            )));
        }
        if self.entries.len() >= self.limits.max_file_count {
            let dirs = largest_dirs(self.entries.keys().map(Deref::deref), &path);
            return Err(DomainError::candidate_limit_exceeded(
                self.limits.max_file_count,
                &dirs,
            ));
        }
        Ok(PendingFile {
            selector: self,
            path,
        })
    }

    /// Records an unstorable entry as skipped outside storable candidate budgets.
    pub(crate) const fn admit_unstorable(mut self) -> Self {
        self.unstorable_skipped = self.unstorable_skipped.saturating_add(1);
        self
    }

    fn push_file(mut self, path: NormalizedPath, content: &str) -> Result<Self, DomainError> {
        let next_total = (self.stored_bytes as u128)
            .saturating_add(path.len() as u128)
            .saturating_add(content.len() as u128);
        let next_bytes = if next_total <= u128::from(self.limits.max_output_size) {
            usize::try_from(next_total).ok()
        } else {
            None
        };
        let Some(next_bytes) = next_bytes else {
            let candidate = FileRecord {
                path: &path,
                content,
            };
            return Err(output_too_large_error(
                self.limits.max_output_size,
                self.entries
                    .iter()
                    .filter_map(|(p, c)| {
                        c.as_deref().map(|content| FileRecord { path: p, content })
                    })
                    .chain(once(candidate)),
            ));
        };
        self.stored_bytes = next_bytes;
        self.entries.insert(path, Some(content.to_owned()));
        Ok(self)
    }

    /// Finalizes selection, sorting stored paths component-wise, and returns a [`Collection`].
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidMetadata`] when a stored path is a directory prefix of another stored path.
    pub(crate) fn finish(
        self,
        label: String,
        revision: Option<String>,
        subpath: Option<Subpath>,
    ) -> Result<Collection, DomainError> {
        let mut files = Vec::new();
        let mut skipped = self.unstorable_skipped;
        for (path, content) in self.entries {
            if let Some(content) = content {
                files.push((path, content));
            } else {
                skipped += 1;
            }
        }
        files.sort_by(|(a, _), (b, _)| cmp_path(a, b));
        ensure_prefix_free(&files)?;
        Ok(Collection {
            label,
            revision,
            subpath,
            files,
            stored_bytes: self.stored_bytes,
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
    /// Stores bounded UTF-8 text, or records the path alone if its body was skipped or binary.
    ///
    /// Rejects oversized bodies with an `O(1)` length check before scanning for NUL bytes.
    pub(crate) fn observe(self, bytes: Option<&[u8]>) -> Result<Selector, DomainError> {
        let max = self.selector.limits.max_file_size;
        let checked = bytes.filter(|b| (b.len() as u64) <= max && memchr(0, b).is_none());
        self.settle(checked)
    }

    /// Like [`Self::observe`], skipping the NUL scan for bytes already verified by the caller.
    pub(crate) fn observe_nul_free(self, bytes: &NulFreeBuf) -> Result<Selector, DomainError> {
        let max = self.selector.limits.max_file_size;
        let checked = Some(bytes.0.as_slice()).filter(|b| (b.len() as u64) <= max);
        self.settle(checked)
    }

    fn settle(mut self, bytes: Option<&[u8]>) -> Result<Selector, DomainError> {
        if let Some(content) = bytes.and_then(|b| str::from_utf8(b).ok()) {
            self.selector = self.selector.push_file(self.path, content)?;
        } else {
            self.selector.entries.insert(self.path, None);
        }
        Ok(self.selector)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::normalized_path;
    use crate::core::policy::{
        MAX_FILE_COUNT, MAX_FILE_SIZE_USIZE, MAX_OUTPUT_SIZE, MAX_OUTPUT_SIZE_USIZE,
    };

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
            let mut selector = Selector::with_limits(Limits::default());
            for path in &paths {
                selector = selector.admit(normalized_path(path))?.observe(None)?;
            }
            let Err(err) = selector.admit(normalized_path(overflow)) else {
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

        // Unstorable entries do not consume storable MAX_FILE_COUNT slots and have no separate cap.
        let mut selector = Selector::with_limits(Limits::default());
        for _ in 0..=MAX_FILE_COUNT {
            selector = selector.admit_unstorable();
        }
        for i in 0..MAX_FILE_COUNT {
            selector = selector
                .admit(normalized_path(&format!("file_{i}.txt")))?
                .observe(Some(b"content"))?;
        }
        let err = selector
            .admit(normalized_path("overflow.txt"))
            .and_then(|pending| pending.observe(Some(b"content")))
            .unwrap_err();
        assert!(matches!(err, DomainError::CandidateLimitExceeded(..)));
        Ok(())
    }

    #[test]
    fn output_overflow_includes_largest_files_diagnostic() -> Result<(), Box<dyn std::error::Error>>
    {
        let chunk = vec![b'x'; MAX_FILE_SIZE_USIZE];
        let mut selector = Selector::with_limits(Limits::default());
        // Fill the output to one file short of its limit; the next file overflows it.
        for i in 0..MAX_OUTPUT_SIZE_USIZE / MAX_FILE_SIZE_USIZE - 1 {
            selector = selector
                .admit(normalized_path(&format!("file_{i:02}.txt")))?
                .observe(Some(&chunk))?;
        }
        let err = selector
            .admit(normalized_path("overflow.txt"))?
            .observe(Some(&chunk))
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains(&format!(
            "digest exceeds the {}.0 MiB output limit",
            MAX_OUTPUT_SIZE / (1024 * 1024)
        )));
        assert!(message.contains("largest files:"));
        assert!(message.contains("file_00.txt"));
        Ok(())
    }

    #[test]
    fn observe_counts_candidates_by_content_outcome() -> Result<(), Box<dyn std::error::Error>> {
        type ObservationRow<'a> = Option<(&'a str, Option<&'a [u8]>)>;
        type ObservationCase<'a> = (ObservationRow<'a>, usize, usize);
        let mut long_utf8 = vec![b'a'; 4095];
        long_utf8.extend_from_slice("€tail\n".as_bytes());
        let mut long_utf8_nul = vec![b'a'; 4095];
        long_utf8_nul.extend_from_slice("€\0tail\n".as_bytes());
        let exact = vec![b'x'; MAX_FILE_SIZE_USIZE];
        let over = vec![b'x'; MAX_FILE_SIZE_USIZE + 1];
        // (candidate, included, skipped)
        let cases: [ObservationCase<'_>; 10] = [
            (Some(("a.txt", Some(b"hello"))), 1, 0),
            (Some(("bin.bin", Some(&[0, 1]))), 0, 1),
            (Some(("long_utf8.txt", Some(&long_utf8))), 1, 0),
            (Some(("long_utf8_nul.bin", Some(&long_utf8_nul))), 0, 1),
            (Some(("bad_utf8", Some(&[0xff]))), 0, 1),
            (Some(("exact.txt", Some(&exact))), 1, 0),
            (Some(("over.txt", Some(&over))), 0, 1),
            (Some(("skipped.txt", None)), 0, 1),
            (Some(("empty.txt", Some(&[]))), 1, 0),
            (None, 0, 1),
        ];
        for (candidate, included, skipped) in cases {
            let label = format!("{candidate:?}");
            let selector = match candidate {
                Some((path, body)) => Selector::with_limits(Limits::default())
                    .admit(normalized_path(path))?
                    .observe(body)?,
                None => Selector::with_limits(Limits::default()).admit_unstorable(),
            };
            let collection = selector.finish("test".into(), None, None)?;
            assert_eq!(collection.files.len(), included, "{label}");
            assert_eq!(collection.skipped, skipped, "{label}");
        }

        let empty = Selector::with_limits(Limits::default()).finish("test".into(), None, None)?;
        assert_eq!(empty.files.len(), 0);
        assert_eq!(empty.skipped, 0);

        let observations: [ObservationRow<'_>; 6] = [
            Some(("a.txt", Some(b"content"))),
            Some(("bin.bin", Some(b"\0"))),
            Some(("bad_utf8", Some(b"\xff"))),
            Some(("skipped.txt", None)),
            None,
            Some(("empty.txt", Some(&[]))),
        ];
        let mut selector = Selector::with_limits(Limits::default());
        for observation in observations {
            selector = match observation {
                Some((path, body)) => selector.admit(normalized_path(path))?.observe(body)?,
                None => selector.admit_unstorable(),
            };
        }
        let collection = selector.finish("test".into(), None, None)?;
        assert_eq!(collection.files.len(), 2);
        assert_eq!(collection.skipped, 4);
        Ok(())
    }

    #[test]
    fn duplicate_at_capacity_is_metadata_error_not_candidate_limit() -> Result<(), DomainError> {
        let selector = Selector::with_limits(Limits {
            max_file_count: 1,
            ..Limits::default()
        })
        .admit(normalized_path("a.txt"))?
        .observe(Some(b"x"))?;
        let err = match selector.admit(normalized_path("a.txt")) {
            Err(err) => err,
            Ok(_) => panic!("expected InvalidMetadata for duplicate path"),
        };
        assert!(
            matches!(&err, DomainError::InvalidMetadata(msg) if msg == "duplicate entry path: a.txt")
        );
        Ok(())
    }

    #[test]
    fn observe_rejects_duplicate_paths_including_skipped() -> Result<(), DomainError> {
        let stored = Some(&b"x"[..]);
        // A skipped candidate still names its path, so it collides with a stored one in either order.
        let cases = [
            (stored, stored),
            (stored, None),
            (None, stored),
            (None, None),
        ];
        for (first, second) in cases {
            let err = Selector::with_limits(Limits::default())
                .admit(normalized_path("a.txt"))?
                .observe(first)
                .and_then(|selector| selector.admit(normalized_path("a.txt"))?.observe(second))
                .unwrap_err();
            assert!(
                matches!(&err, DomainError::InvalidMetadata(msg) if msg == "duplicate entry path: a.txt")
            );
        }

        // I-01 applies only to stored `Collection`, so a skipped file does not conflict with a nested stored file.
        for ((first_path, first_body), (second_path, second_body)) in [
            (("a", None), ("a/b", Some(&b"nested"[..]))),
            (("a/b", Some(&b"nested"[..])), ("a", None)),
        ] {
            let collection = Selector::with_limits(Limits::default())
                .admit(normalized_path(first_path))?
                .observe(first_body)?
                .admit(normalized_path(second_path))?
                .observe(second_body)?
                .finish("test".into(), None, None)?;
            assert_eq!(collection.files.len(), 1);
            assert_eq!(collection.iter().next().unwrap().path, "a/b");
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
        let path_heavy_files = [
            FileRecord {
                path: "long/path/file.txt",
                content: "1",
            },
            FileRecord {
                path: "b.txt",
                content: "22222",
            },
        ];
        let cases: [LargestCase<'_>; 3] = [
            (
                &stability_files,
                &[
                    ("f5_a.txt", 13),
                    ("f5_b.txt", 13),
                    ("f6.txt", 12),
                    ("f4.txt", 10),
                    ("f3.txt", 9),
                ],
            ),
            (
                &tie_files,
                &[
                    ("src-test/b.rs", 17),
                    ("src/a.rs", 12),
                    ("a.rs", 8),
                    ("z.rs", 8),
                ],
            ),
            // Long paths count toward the same budget `push_file` enforces, so a long-path
            // short-body file outranks a short-path long-body one.
            (
                &path_heavy_files,
                &[("long/path/file.txt", 19), ("b.txt", 10)],
            ),
        ];
        for (files, ranked) in cases {
            let expected: Vec<(&str, usize)> = ranked
                .iter()
                .copied()
                .take(OVERFLOW_LARGEST_FILES)
                .collect();
            let DomainError::OutputTooLarge(details) =
                output_too_large_error(MAX_OUTPUT_SIZE, files.iter().copied())
            else {
                panic!("expected OutputTooLarge");
            };
            let actual: Vec<(&str, usize)> = details
                .largest
                .iter()
                .map(|(path, size)| (path.as_ref(), *size))
                .collect();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn collection_preserves_sorted_records_and_total_bytes() -> Result<(), DomainError> {
        let selector = Selector::with_limits(Limits::default())
            .push_file(normalized_path("path/to/first.rs"), "pub fn first() {}")?
            .push_file(normalized_path("second.txt"), "second content\n")?;
        let storage = selector.finish(String::new(), None, None)?;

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
            .try_fold(Selector::with_limits(Limits::default()), |state, record| {
                state.push_file(normalized_path(record.path), record.content)
            })?;
        let reconstructed = reconstructed.finish(String::new(), None, None)?;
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
            let mut selector = Selector::with_limits(Limits::default());
            for path in pushed {
                selector = selector.push_file(normalized_path(path), "content")?;
            }
            let storage = selector.finish(String::new(), None, None)?;

            let paths: Vec<&str> = storage.iter().map(|f| f.path).collect();
            assert_eq!(paths, expected);
        }

        let files = sorted_from(&["z/file.rs", "a/file.rs", "m/file.rs"])?;
        assert_eq!(files.path_at(0), "a/file.rs");
        assert_eq!(files.path_at(1), "m/file.rs");
        assert_eq!(files.path_at(2), "z/file.rs");

        let err = output_too_large_error(MAX_OUTPUT_SIZE, files.iter());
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

    fn sorted_from(paths: &[&str]) -> Result<Collection, DomainError> {
        let mut selector = Selector::with_limits(Limits::default());
        for path in paths {
            selector = selector.push_file(normalized_path(path), "x")?;
        }
        selector.finish(String::new(), None, None)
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
            let got = top_largest(entries.iter().copied(), limit);
            assert_eq!(got, expected, "limit={limit}");
        }

        // Byte order puts '-' (0x2D) before '/' (0x2F); component order has "src" < "src-test".
        let entries = [("src/", 4), ("src-test/", 4)];
        assert_eq!(top_largest(entries, 2), [("src/", 4), ("src-test/", 4)]);
        assert_eq!(top_largest(entries, 1), [("src/", 4)]);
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
            match Selector::with_limits(Limits::default()).push_file(path.clone(), &content) {
                Ok(selector) => {
                    assert!(fits, "content length {content_len} must be rejected");
                    assert_eq!(selector.stored_bytes, MAX_OUTPUT_SIZE_USIZE);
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

    #[test]
    fn nul_free_buf_pushes_by_value_and_respects_max_file_size() {
        let buf = NulFreeBuf::new()
            .push_checked(b"hello ")
            .and_then(|b| b.push_checked(b"world"))
            .expect("NUL-free chunks should accumulate");
        assert!(
            NulFreeBuf::new()
                .push_checked(b"ok")
                .unwrap()
                .push_checked(b"\0bad")
                .is_none()
        );

        let limits = Limits {
            max_file_size: 11,
            ..Limits::default()
        };
        let collection = Selector::with_limits(limits)
            .admit(normalized_path("ok.txt"))
            .unwrap()
            .observe_nul_free(&buf)
            .unwrap()
            .finish("r".into(), None, None)
            .unwrap();
        assert_eq!(collection.len(), 1);
        assert_eq!(collection.iter().next().unwrap().content, "hello world");

        let tight = Limits {
            max_file_size: 10,
            ..Limits::default()
        };
        let skipped = Selector::with_limits(tight)
            .admit(normalized_path("big.txt"))
            .unwrap()
            .observe_nul_free(&buf)
            .unwrap()
            .finish("r".into(), None, None)
            .unwrap();
        assert_eq!(skipped.len(), 0);
        assert_eq!(skipped.skipped(), 1);
    }
}
