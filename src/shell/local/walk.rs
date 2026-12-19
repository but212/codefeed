//! Candidate discovery: a sorted, gitignore-aware walk and per-entry path classification.
//!
//! The walk loads each directory's `.gitignore` rules once, when entering it, and the same bytes
//! both validate the file and compile its rules. No later step reads it again.

use std::fs;
use std::io;
#[cfg(windows)]
use std::path::Component;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::vec;

use ignore::gitignore::Gitignore;

use crate::core::error::DomainError;
use crate::core::path::{
    AdmittedDir, Candidate, NormalizedPath, Subpath, admit_dir, classify_leaf,
};
use crate::core::policy::{ExcludePatterns, Limits, MAX_FILE_SIZE, compile_gitignore};
use crate::shell::error::IngestError;
use crate::shell::io::read_capped;

/// Resolves `root` to a canonical directory path, failing with [`DomainError::InvalidSource`]
/// when it cannot be resolved or is not a directory.
pub(super) fn validate_root(root: &Path) -> Result<PathBuf, IngestError> {
    let root_display = root.display();
    let canonical = fs::canonicalize(root)
        .map_err(|error| DomainError::invalid_source(format!("{root_display} ({error})")))?;
    if !canonical.is_dir() {
        let display = canonical.display();
        return Err(DomainError::invalid_source(format!("{display} is not a directory")).into());
    }
    Ok(canonical)
}

/// Walk entry yielded by [`Walk`] in sorted traversal order.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum WalkEntry {
    /// Storable relative path paired with its local filesystem path.
    File(NormalizedPath, PathBuf),
    /// Path that cannot be stored (non-UTF-8 or over `MAX_PATH_BYTES`).
    Unstorable,
}

/// Depth-first walk in file-name order. The frames are the directories on the current path, innermost last.
/// Excluded directories are pruned here, so neither their children nor their `.gitignore` is ever read.
pub(super) struct Walk<'a> {
    output: Option<&'a Path>,
    exclude: &'a ExcludePatterns,
    aborted: &'a AtomicBool,
    limits: Limits,
    ancestor_rules: Vec<Gitignore>,
    frames: Vec<Frame>,
}

/// One entered directory: its children not yet visited, the rules its `.gitignore` compiled to, and
/// its admitted state.
struct Frame {
    entries: vec::IntoIter<fs::DirEntry>,
    rules: Gitignore,
    admitted: AdmittedDir,
}

impl<'a> Walk<'a> {
    /// Enters `root` (or `root/subpath` after loading ancestor `.gitignore` rules and verifying each
    /// subpath segment). Failure ends the run before any candidate.
    pub(super) fn new(
        root: &Path,
        subpath: Option<&Subpath>,
        output: Option<&'a Path>,
        exclude: &'a ExcludePatterns,
        aborted: &'a AtomicBool,
        limits: Limits,
    ) -> Result<Self, IngestError> {
        let mut ancestor_rules = Vec::new();
        let mut target = root.to_path_buf();
        let mut ignored_by_ancestor = false;
        if let Some(sp) = subpath {
            for seg in sp.split('/') {
                #[cfg(windows)]
                {
                    let mut comps = Path::new(seg).components();
                    if !matches!(
                        (comps.next(), comps.next()),
                        (Some(Component::Normal(_)), None)
                    ) {
                        return Err(DomainError::invalid_source(format!(
                            "invalid --path subpath: {sp}"
                        ))
                        .into());
                    }
                }
                if !ignored_by_ancestor {
                    ancestor_rules.push(read_rules(&target, MAX_FILE_SIZE)?);
                }
                target.push(seg);
                let meta = match fs::symlink_metadata(&target) {
                    Ok(meta) => meta,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        return Err(DomainError::invalid_source(format!(
                            "subpath not found: {sp}"
                        ))
                        .into());
                    }
                    Err(err) => return Err(IngestError::io_at(&target, &err)),
                };
                if meta.is_symlink() || !meta.is_dir() {
                    return Err(DomainError::invalid_source(format!(
                        "subpath is not a directory: {sp}"
                    ))
                    .into());
                }
                if !ignored_by_ancestor && is_ignored(&ancestor_rules, &[], &target, true) {
                    ignored_by_ancestor = true;
                }
            }
        }
        let frames = if ignored_by_ancestor {
            Vec::new()
        } else {
            vec![Frame::enter(&target, AdmittedDir::root(), limits)?]
        };
        Ok(Self {
            output,
            exclude,
            aborted,
            limits,
            ancestor_rules,
            frames,
        })
    }

    fn next_candidate(&mut self) -> Result<Option<WalkEntry>, IngestError> {
        // Check cancellation even between entries that never yield a slot.
        while !self.frames.is_empty() && !self.aborted.load(Ordering::Relaxed) {
            let top = self.frames.len() - 1;
            let Some(entry) = self.frames[top].entries.next() else {
                self.frames.pop();
                continue;
            };
            let name = entry.file_name();
            let name = name.as_encoded_bytes();
            let kind = entry
                .file_type()
                .map_err(|err| IngestError::io_at(&entry.path(), &err))?;
            if !kind.is_dir() && !kind.is_file() {
                continue;
            }
            let path = entry.path();
            if is_ignored(&self.ancestor_rules, &self.frames, &path, kind.is_dir()) {
                continue;
            }
            let parent = &self.frames[top].admitted;
            if kind.is_dir() {
                if let Some(child) = admit_dir(parent.clone(), name, self.exclude) {
                    self.frames.push(Frame::enter(&path, child, self.limits)?);
                }
            } else if self.output != Some(path.as_path())
                && let Some(candidate) =
                    classify_leaf(parent, name, self.exclude, self.limits.max_path_depth)?
            {
                match candidate {
                    Candidate::Valid(relative) => {
                        return Ok(Some(WalkEntry::File(relative, path)));
                    }
                    Candidate::Unstorable => {
                        return Ok(Some(WalkEntry::Unstorable));
                    }
                }
            }
        }
        Ok(None)
    }
}

impl Iterator for Walk<'_> {
    type Item = Result<WalkEntry, IngestError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_candidate().transpose()
    }
}

impl Frame {
    /// Reads `dir`'s `.gitignore`, then lists `dir` with children in file-name order.
    fn enter(dir: &Path, admitted: AdmittedDir, limits: Limits) -> Result<Self, IngestError> {
        let rules = read_rules(dir, MAX_FILE_SIZE)?;
        let mut entries = list_dir(dir, limits.max_dir_entries)?;
        entries.sort_by_cached_key(fs::DirEntry::file_name);
        Ok(Self {
            entries: entries.into_iter(),
            rules,
            admitted,
        })
    }
}

/// Lists `dir`, failing once it holds more than `max_dir_entries` entries, so the listing is bounded
/// before any entry is classified.
fn list_dir(dir: &Path, max_dir_entries: usize) -> Result<Vec<fs::DirEntry>, IngestError> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).map_err(|err| IngestError::io_at(dir, &err))? {
        if entries.len() >= max_dir_entries {
            return Err(DomainError::invalid_metadata(format!(
                "directory exceeds {max_dir_entries} entries: {}",
                dir.display()
            ))
            .into());
        }
        entries.push(entry.map_err(|err| IngestError::io_at(dir, &err))?);
    }
    Ok(entries)
}

/// Whether the closest `.gitignore` that has an opinion on `path` excludes it. A `!` pattern there re-includes it.
fn is_ignored(ancestor_rules: &[Gitignore], frames: &[Frame], path: &Path, is_dir: bool) -> bool {
    frames
        .iter()
        .rev()
        .map(|frame| frame.rules.matched(path, is_dir))
        .chain(
            ancestor_rules
                .iter()
                .rev()
                .map(|rules| rules.matched(path, is_dir)),
        )
        .find(|found| !found.is_none())
        .is_some_and(|found| found.is_ignore())
}

/// Reads `dir`'s `.gitignore`. A missing file, or a directory, contributes no rules. A symlink, a path
/// that is neither a regular file nor a directory (such as a FIFO), a file over `max_file_size`, or
/// content rejected by [`compile_gitignore`] fails the run.
fn read_rules(dir: &Path, max_file_size: u64) -> Result<Gitignore, IngestError> {
    let gitignore = dir.join(".gitignore");
    let meta = match fs::symlink_metadata(&gitignore) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Gitignore::empty()),
        Err(err) => return Err(IngestError::io_at(&gitignore, &err)),
    };
    if meta.is_symlink() {
        return Err(IngestError::sanitized_io(
            io::ErrorKind::InvalidInput,
            format!("{}: symbolic link is not followed", gitignore.display()),
        ));
    }
    if meta.is_dir() {
        return Ok(Gitignore::empty());
    }
    if !meta.is_file() {
        return Err(IngestError::sanitized_io(
            io::ErrorKind::InvalidInput,
            format!("{}: not a regular file", gitignore.display()),
        ));
    }
    let capacity = usize::try_from(meta.len().min(max_file_size)).unwrap_or(0);
    let file = fs::File::open(&gitignore).map_err(|err| IngestError::io_at(&gitignore, &err))?;
    let mut bytes = Vec::with_capacity(capacity);
    read_capped(file, max_file_size, &mut bytes)
        .map_err(|err| IngestError::io_at(&gitignore, &err))?;
    if (bytes.len() as u64) > max_file_size {
        return Err(IngestError::sanitized_io(
            io::ErrorKind::FileTooLarge,
            format!("{}: file exceeds the size limit", gitignore.display()),
        ));
    }
    compile_gitignore(dir, bytes.as_slice()).map_err(|msg| {
        IngestError::sanitized_io(
            io::ErrorKind::InvalidData,
            format!("{}: {msg}", gitignore.display()),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::policy::{MAX_FILE_SIZE, MAX_FILE_SIZE_USIZE, MAX_PATH_DEPTH};
    use crate::shell::testing::TempDirGuard;
    use ignore::WalkBuilder;

    static NOT_CANCELLED: AtomicBool = AtomicBool::new(false);

    /// Nested rules, negation, anchoring, directory-only patterns, pruning, BOM, and an invalid glob.
    /// `build/` and `sub/cache/` hold non-UTF-8 `.gitignore` files that must never be read.
    fn write_reference_fixture(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
        fs::write(
            root.join(".gitignore"),
            "*.log\n!keep.log\n/top_only\nbuild/\npruned_parent/\n*.level\ntarget_dir_only/\ntarget_either\n",
        )?;
        fs::write(root.join("a.log"), "a")?;
        fs::write(root.join("keep.log"), "keep")?;
        fs::write(root.join("top_only"), "anchored")?;
        fs::write(root.join("b.txt"), "b")?;
        fs::write(root.join(".hidden.txt"), "hidden")?;

        fs::create_dir_all(root.join(".h"))?;
        fs::write(root.join(".h").join("x.txt"), "x")?;

        fs::create_dir_all(root.join("build"))?;
        fs::write(root.join("build").join(".gitignore"), b"\xff\n")?;
        fs::write(root.join("build").join("inside.txt"), "inside")?;

        fs::create_dir_all(root.join("sub").join("deeper"))?;
        fs::write(
            root.join("sub").join(".gitignore"),
            "secret.txt\n*.tmp\ncache/\n",
        )?;
        fs::write(root.join("sub").join("secret.txt"), "s")?;
        fs::write(root.join("sub").join("top_only"), "nested")?;
        fs::write(root.join("sub").join("x.tmp"), "t")?;
        fs::write(root.join("sub").join("keep.log"), "k")?;
        fs::write(
            root.join("sub").join("deeper").join(".gitignore"),
            "!secret.txt\n",
        )?;
        fs::write(root.join("sub").join("deeper").join("secret.txt"), "s")?;
        fs::write(root.join("sub").join("deeper").join("y.tmp"), "y")?;

        fs::create_dir_all(root.join("sub").join("cache"))?;
        fs::write(root.join("sub").join("cache").join(".gitignore"), b"\xff\n")?;
        fs::write(root.join("sub").join("cache").join("data.txt"), "data")?;

        fs::create_dir_all(root.join("bom"))?;
        fs::write(root.join("bom").join(".gitignore"), "\u{feff}*.bak\n")?;
        fs::write(root.join("bom").join("x.bak"), "x")?;
        fs::write(root.join("bom").join("y.txt"), "y")?;

        fs::create_dir_all(root.join("bom_double"))?;
        fs::write(
            root.join("bom_double").join(".gitignore"),
            "\u{feff}\u{feff}*.bak\n",
        )?;
        fs::write(root.join("bom_double").join("x.bak"), "x")?;
        fs::write(root.join("bom_double").join("y.txt"), "y")?;

        fs::create_dir_all(root.join("bad"))?;
        fs::write(root.join("bad").join(".gitignore"), "[\n*.dat\n")?;
        fs::write(root.join("bad").join("z.dat"), "z")?;
        fs::write(root.join("bad").join("z.txt"), "z")?;

        fs::create_dir_all(root.join("pruned_parent"))?;
        fs::write(
            root.join("pruned_parent").join(".gitignore"),
            "!reinclude.txt\n",
        )?;
        fs::write(root.join("pruned_parent").join("reinclude.txt"), "r")?;

        fs::write(root.join("root_dropped.level"), "d")?;
        fs::create_dir_all(root.join("tier").join("deep"))?;
        fs::write(root.join("tier").join(".gitignore"), "!keep.level\n")?;
        fs::write(root.join("tier").join("keep.level"), "k")?;
        fs::write(root.join("tier").join("other.level"), "o")?;
        fs::write(
            root.join("tier").join("deep").join(".gitignore"),
            "keep.level\n",
        )?;
        fs::write(root.join("tier").join("deep").join("keep.level"), "k")?;

        fs::create_dir_all(root.join("sub_slash").join("target_dir_only"))?;
        fs::write(
            root.join("sub_slash")
                .join("target_dir_only")
                .join("child.txt"),
            "c",
        )?;
        fs::create_dir_all(root.join("sub_slash").join("target_either"))?;
        fs::write(
            root.join("sub_slash")
                .join("target_either")
                .join("child.txt"),
            "c",
        )?;
        fs::create_dir_all(root.join("sub_file"))?;
        fs::write(root.join("sub_file").join("target_dir_only"), "file")?;
        fs::write(root.join("sub_file").join("target_either"), "file")?;

        fs::create_dir_all(root.join("bom_mixed"))?;
        fs::write(
            root.join("bom_mixed").join(".gitignore"),
            "\u{feff}# Comment\n\n*.bomdrop\n",
        )?;
        fs::write(root.join("bom_mixed").join("drop.bomdrop"), "d")?;
        fs::write(root.join("bom_mixed").join("keep.txt"), "k")?;
        fs::write(
            root.join("bom_mixed").join("bom_content.txt"),
            "\u{feff}bom body",
        )?;

        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("b.txt"), root.join("link.txt"))?;
        Ok(())
    }

    #[test]
    fn walk_matches_ignore_crate_reference() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("walk_reference")?;
        write_reference_fixture(&root)?;

        let relative_string = |path: &Path| {
            path.strip_prefix(&*root)
                .expect("entry under root")
                .to_string_lossy()
                .replace('\\', "/")
        };
        let exclude = ExcludePatterns::default();
        let ours: Vec<String> = Walk::new(
            &root,
            None,
            None,
            &exclude,
            &NOT_CANCELLED,
            Limits::default(),
        )
        .expect("walk opens the root")
        .map(|item| match item.expect("walk succeeds") {
            WalkEntry::File(relative, path) => {
                assert_eq!(&*relative, relative_string(&path));
                relative.to_string()
            }
            WalkEntry::Unstorable => panic!("fixture paths are storable"),
        })
        .collect();
        let reference: Vec<String> = WalkBuilder::new(&*root)
            .hidden(false)
            .filter_entry(|entry| {
                entry.depth() == 0 || !entry.file_name().as_encoded_bytes().starts_with(b".")
            })
            .ignore(false)
            .git_ignore(true)
            .git_global(false)
            .git_exclude(false)
            .require_git(false)
            .parents(false)
            .follow_links(false)
            .sort_by_file_name(std::cmp::Ord::cmp)
            .build()
            .map(|entry| entry.expect("reference walk succeeds"))
            .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
            .map(|entry| relative_string(entry.path()))
            .collect();
        assert_eq!(ours, reference);

        // Equality alone would also hold if both sides were empty, so pin the rules themselves.
        let kept = [
            "keep.log",
            "b.txt",
            "sub/top_only",
            "sub/keep.log",
            "sub/deeper/secret.txt",
            "bom/y.txt",
            "bom_double/y.txt",
            "bad/z.txt",
            "tier/keep.level",
            "sub_file/target_dir_only",
            "bom_mixed/keep.txt",
            "bom_mixed/bom_content.txt",
        ];
        let dropped = [
            "a.log",
            "top_only",
            "sub/secret.txt",
            "sub/x.tmp",
            "sub/deeper/y.tmp",
            "build/inside.txt",
            "sub/cache/data.txt",
            "bom/x.bak",
            "bom_double/x.bak",
            "bad/z.dat",
            ".hidden.txt",
            ".h/x.txt",
            "pruned_parent/reinclude.txt",
            "root_dropped.level",
            "tier/other.level",
            "tier/deep/keep.level",
            "sub_slash/target_dir_only/child.txt",
            "sub_slash/target_either/child.txt",
            "sub_file/target_either",
            "bom_mixed/drop.bomdrop",
        ];
        for path in kept {
            assert!(
                ours.iter().any(|found| found == path),
                "{path} missing from {ours:?}"
            );
        }
        for path in dropped {
            assert!(
                !ours.iter().any(|found| found == path),
                "{path} present in {ours:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn walk_enforces_depth_limit() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("walk_depth_limit")?;
        let mut deepest = root.to_path_buf();
        for _ in 0..MAX_PATH_DEPTH {
            deepest.push("d");
            fs::create_dir(&deepest)?;
        }
        let exclude = ExcludePatterns::default();
        assert!(
            Walk::new(
                &root,
                None,
                None,
                &exclude,
                &NOT_CANCELLED,
                Limits::default()
            )?
            .next()
            .is_none()
        );
        // Empty directory at depth MAX_PATH_DEPTH + 1 does not abort (C1).
        let empty_over = deepest.join("empty_over");
        fs::create_dir(&empty_over)?;
        assert!(
            Walk::new(
                &root,
                None,
                None,
                &exclude,
                &NOT_CANCELLED,
                Limits::default()
            )?
            .next()
            .is_none()
        );

        // A candidate file inside a directory at depth MAX_PATH_DEPTH + 1 fails.
        let over_leaf = empty_over.join("too_deep.txt");
        fs::write(&over_leaf, "past the depth limit")?;
        let item = Walk::new(
            &root,
            None,
            None,
            &exclude,
            &NOT_CANCELLED,
            Limits::default(),
        )?
        .next();
        assert!(
            matches!(item, Some(Err(IngestError::Domain(DomainError::InvalidMetadata(ref msg))))
            if msg.contains("path exceeds maximum directory depth"))
        );
        fs::remove_file(&over_leaf)?;

        fs::create_dir(deepest.join("pruned"))?;
        fs::write(deepest.join("pruned/.gitignore"), b"\xff\n")?;
        let prune = ExcludePatterns::new(["pruned/"])?;
        assert!(
            Walk::new(&root, None, None, &prune, &NOT_CANCELLED, Limits::default())?
                .next()
                .is_none()
        );

        let leaf = deepest.join("file.txt");
        fs::write(&leaf, "at the depth limit")?;
        let relative = format!("{}file.txt", "d/".repeat(MAX_PATH_DEPTH));
        let item = Walk::new(&root, None, None, &prune, &NOT_CANCELLED, Limits::default())?.next();
        assert!(matches!(
            item,
            Some(Ok(WalkEntry::File(path, entry_path))) if *path == relative && entry_path == leaf
        ));
        Ok(())
    }

    #[test]
    fn cancelled_walk_does_not_open_a_directory_after_its_last_candidate()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("walk_cancelled")?;
        fs::write(root.join("a.txt"), "first candidate")?;
        fs::create_dir(root.join("z"))?;
        // No more candidates will be yielded. Reading the tail is observable only via this error.
        fs::write(root.join("z/.gitignore"), b"\xff\n")?;

        let exclude = ExcludePatterns::default();
        let aborted = AtomicBool::new(false);
        let mut walk = Walk::new(&root, None, None, &exclude, &aborted, Limits::default())?;
        let first = walk.next().expect("first file is yielded")?;
        assert!(matches!(first, WalkEntry::File(_, path) if path == root.join("a.txt")));
        aborted.store(true, Ordering::Relaxed);
        assert!(walk.next().is_none());
        Ok(())
    }

    #[test]
    fn gitignore_is_read_once_per_directory() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("gitignore_read_once")?;
        fs::create_dir(root.join("sub"))?;
        fs::write(root.join("sub").join(".gitignore"), "two.txt\n")?;
        fs::write(root.join("sub").join("one.txt"), "one")?;
        fs::write(root.join("sub").join("two.txt"), "two")?;

        let binding = ExcludePatterns::default();
        let mut walk = Walk::new(
            &root,
            None,
            None,
            &binding,
            &NOT_CANCELLED,
            Limits::default(),
        )?;
        let first = walk.next().expect("one.txt is yielded")?;
        assert!(matches!(first, WalkEntry::File(_, path) if path == root.join("sub/one.txt")));

        // Corrupt the rules after they were read. A second read would fail with InvalidData;
        // the walk must keep the rules it already holds, so two.txt stays excluded and the walk ends.
        fs::write(root.join("sub").join(".gitignore"), b"\xff\n")?;
        assert!(walk.next().is_none());
        Ok(())
    }

    #[test]
    fn directory_with_more_entries_than_the_limit_fails_before_listing_all()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::core::policy::MAX_DIR_ENTRIES;

        let root = TempDirGuard::new("walk_dir_entry_limit")?;
        // Hidden entries never become candidates, so only the listing limit can stop them.
        for index in 0..=MAX_DIR_ENTRIES {
            fs::write(root.join(format!(".h{index}")), "")?;
        }
        let exclude = ExcludePatterns::default();
        let err = Walk::new(
            &root,
            None,
            None,
            &exclude,
            &NOT_CANCELLED,
            Limits::default(),
        )
        .err();
        assert!(
            matches!(&err, Some(IngestError::Domain(DomainError::InvalidMetadata(msg))) if msg.contains("exceeds")),
            "expected directory entry limit failure, got: {err:?}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_gitignore_fails_the_run() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let root = TempDirGuard::new("unreadable_gitignore")?;
        let gitignore = root.join(".gitignore");
        fs::write(&gitignore, "secret.txt\n")?;
        fs::set_permissions(&gitignore, fs::Permissions::from_mode(0o0000))?;

        let res = read_rules(&root, MAX_FILE_SIZE);
        let _ = fs::set_permissions(&gitignore, fs::Permissions::from_mode(0o0644));

        let err = res.unwrap_err();
        assert!(
            matches!(&err, IngestError::Io(io_err) if io_err.kind() == io::ErrorKind::PermissionDenied),
            "expected IngestError::Io with ErrorKind::PermissionDenied, got: {err:?}"
        );
        Ok(())
    }

    #[test]
    fn read_rules_handles_content_size_directory_and_metadata_boundaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let cases: [(&str, Vec<u8>, io::ErrorKind); 2] = [
            (
                "non_utf8_gitignore",
                b"# caf\xe9\nsecret.txt\n".to_vec(),
                io::ErrorKind::InvalidData,
            ),
            (
                "oversized_gitignore",
                vec![b'#'; MAX_FILE_SIZE_USIZE + 1],
                io::ErrorKind::FileTooLarge,
            ),
        ];
        for (name, content, kind) in cases {
            let root = TempDirGuard::new(name)?;
            fs::write(root.join(".gitignore"), content)?;

            let err = read_rules(&root, MAX_FILE_SIZE).unwrap_err();
            assert!(
                matches!(&err, IngestError::Io(io_err) if io_err.kind() == kind),
                "{name}: expected IngestError::Io with {kind:?}, got: {err:?}"
            );
            assert!(err.to_string().contains(".gitignore"), "{name}: {err}");
        }

        let limit_root = TempDirGuard::new("gitignore_at_limit")?;
        // The rule sits on the last line, so it applies only if the whole file is parsed.
        let mut content = vec![b'#'; MAX_FILE_SIZE_USIZE - b"\nsecret.txt".len()];
        content.extend_from_slice(b"\nsecret.txt");
        fs::write(limit_root.join(".gitignore"), content)?;
        let rules = read_rules(&limit_root, MAX_FILE_SIZE)?;
        assert!(
            rules
                .matched(limit_root.join("secret.txt"), false)
                .is_ignore()
        );

        let dir_root = TempDirGuard::new("gitignore_directory")?;
        fs::create_dir(dir_root.join(".gitignore"))?;
        assert!(read_rules(&dir_root, MAX_FILE_SIZE)?.is_empty());

        // A NUL byte makes std reject the path before the syscall, on every platform.
        let err = read_rules(Path::new("dir\0name"), MAX_FILE_SIZE)
            .expect_err("only NotFound means no rules");
        match err {
            IngestError::Io(err) => {
                assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
                assert!(err.to_string().contains(".gitignore"), "got: {err}");
            }
            other => panic!("expected IngestError::Io, got {other:?}"),
        }
        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[cfg_attr(
        windows,
        ignore = "creating a symlink on Windows requires Developer Mode or elevation"
    )]
    #[test]
    fn symlinked_gitignore_fails_the_run() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("symlinked_gitignore")?;
        let rules = root.join("rules.txt");
        fs::write(&rules, "secret.txt\n")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&rules, root.join(".gitignore"))?;
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&rules, root.join(".gitignore"))?;

        let err = read_rules(&root, MAX_FILE_SIZE).unwrap_err();
        assert!(matches!(err, IngestError::Io(_)), "got: {err:?}");
        assert!(err.to_string().contains(".gitignore"), "got: {err}");
        Ok(())
    }

    fn walk_with<'a>(
        root: &Path,
        subpath: Option<&Subpath>,
        exclude: &'a ExcludePatterns,
    ) -> Result<Walk<'a>, IngestError> {
        Walk::new(
            root,
            subpath,
            None,
            exclude,
            &NOT_CANCELLED,
            Limits::default(),
        )
    }

    #[test]
    fn subpath_inherits_ancestor_gitignore_and_rejects_missing_or_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("walk_subpath")?;
        fs::write(root.join(".gitignore"), "*.log\n")?;
        fs::create_dir_all(root.join("crates/core/src"))?;
        fs::write(root.join("crates/core/src/lib.rs"), "pub fn ok() {}")?;
        fs::write(root.join("crates/core/debug.log"), "ignored")?;
        fs::write(root.join("outside.txt"), "outside")?;

        let sp = Subpath::new("crates/core").unwrap();
        let exclude = ExcludePatterns::default();
        let found: Vec<String> = walk_with(&root, Some(&sp), &exclude)?
            .map(|res| match res.unwrap() {
                WalkEntry::File(path, _) => path.to_string(),
                WalkEntry::Unstorable => "<unstorable>".into(),
            })
            .collect();
        assert_eq!(found, ["src/lib.rs"]);

        let missing = Subpath::new("crates/missing").unwrap();
        assert!(matches!(
            walk_with(&root, Some(&missing), &exclude),
            Err(IngestError::Domain(DomainError::InvalidSource(_)))
        ));

        let file_target = Subpath::new("outside.txt").unwrap();
        assert!(matches!(
            walk_with(&root, Some(&file_target), &exclude),
            Err(IngestError::Domain(DomainError::InvalidSource(_)))
        ));

        // Exists and is a directory, but all entries are excluded -> Ok with 0 files.
        let exclude_all = ExcludePatterns::new(["*"]).unwrap();
        let empty: Vec<_> =
            walk_with(&root, Some(&sp), &exclude_all)?.collect::<Result<Vec<_>, _>>()?;
        assert_eq!(empty, [] as [WalkEntry; 0]);
        Ok(())
    }

    #[test]
    fn subpath_respects_ancestor_dir_gitignore_and_rejects_drive_prefix()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("walk_subpath_ignored_dir")?;
        fs::write(root.join(".gitignore"), "ignored_dir/\n")?;
        fs::create_dir_all(root.join("ignored_dir/sub"))?;
        fs::write(root.join("ignored_dir/.gitignore"), "[[:digit:]]\n")?;
        fs::write(root.join("ignored_dir/sub/file.txt"), "hidden")?;

        let sp = Subpath::new("ignored_dir/sub").unwrap();
        let exclude = ExcludePatterns::default();
        let found: Vec<_> =
            walk_with(&root, Some(&sp), &exclude)?.collect::<Result<Vec<_>, _>>()?;
        assert!(
            found.is_empty(),
            "ancestor dir gitignore must apply: {found:?}"
        );

        #[cfg(windows)]
        {
            let drive = Subpath::new("C:").unwrap();
            assert!(matches!(
                walk_with(&root, Some(&drive), &exclude),
                Err(IngestError::Domain(DomainError::InvalidSource(_)))
            ));
        }
        Ok(())
    }
}
