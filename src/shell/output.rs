//! Output delivery: target resolution, atomic file replacement, and stdout streaming.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{self, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use crate::core::sanitize_single_line;
use crate::core::{DomainError, OutputTarget, RenderError};
use crate::shell::error::IngestError;
#[cfg(unix)]
use crate::shell::io::write_stderr_line;

/// Returns the parent directory of `path`, or `.` when `path` is a bare filename.
#[must_use]
fn output_parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Splits an output file path into `(parent_dir, file_name)`, rejecting directory-suffixed paths
/// (`out/`, `out/.`) or paths without a filename component.
fn split_output_path(path: &Path) -> Result<(&Path, &OsStr), IngestError> {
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
        .ok_or_else(|| IngestError::Domain(DomainError::usage("output path has no filename")))?;
    Ok((output_parent_dir(path), file_name))
}

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Canonical output file target preserving its parent directory and canonical path.
#[derive(Debug)]
pub(super) struct ResolvedFile {
    canonical_parent: PathBuf,
    canonical_path: PathBuf,
}

impl ResolvedFile {
    /// Canonical file path used for local-walk self-exclusion and atomic rename.
    pub(super) fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }
}

/// Output target resolved against the filesystem.
/// Only [`resolve`] constructs it, so collection and delivery never receive an
/// unresolved request.
#[derive(Debug)]
pub(super) enum ResolvedOutput {
    Stdout,
    File(ResolvedFile),
}

impl ResolvedOutput {
    /// Canonical file target to exclude from the local walk, if any.
    pub(super) fn file(&self) -> Option<&ResolvedFile> {
        match self {
            Self::Stdout => None,
            Self::File(file) => Some(file),
        }
    }
}

/// Resolves an [`OutputTarget`] into its delivery destination: stdout passes through, and a
/// file target becomes the canonical path the digest is written to.
pub(super) fn resolve(target: &OutputTarget) -> Result<ResolvedOutput, IngestError> {
    match target {
        OutputTarget::Stdout => Ok(ResolvedOutput::Stdout),
        OutputTarget::File(path) => {
            let (parent, file_name) = split_output_path(path)?;
            let canonical_parent = fs::canonicalize(parent).map_err(|e| {
                IngestError::sanitized_io(
                    e.kind(),
                    format!(
                        "failed to resolve output directory '{}': {e}",
                        parent.display()
                    ),
                )
            })?;
            if !canonical_parent.is_dir() {
                return Err(IngestError::Domain(DomainError::usage(format!(
                    "output directory '{}' is not a directory",
                    parent.display()
                ))));
            }
            let candidate_path = canonical_parent.join(file_name);
            let canonical_path = match fs::symlink_metadata(&candidate_path) {
                Ok(meta) if meta.is_dir() => {
                    return Err(IngestError::Domain(DomainError::usage(
                        "output path is a directory",
                    )));
                }
                // Canonicalize an existing regular file so case-insensitive matches
                // (e.g. Windows/macOS) align with on-disk paths during exclusion checks.
                #[cfg(any(windows, target_os = "macos"))]
                Ok(meta) if !meta.is_symlink() => {
                    fs::canonicalize(&candidate_path).unwrap_or(candidate_path)
                }
                _ => candidate_path,
            };
            Ok(ResolvedOutput::File(ResolvedFile {
                canonical_parent,
                canonical_path,
            }))
        }
    }
}

/// Streams buffered digest bytes to stdout.
pub(super) fn deliver_stdout(bytes: &[u8]) -> Result<(), IngestError> {
    let stdout = io::stdout();
    render_stdout_to(&mut stdout.lock(), bytes)
}

/// Streams a digest directly into a temporary file and atomically replaces `file` on success.
/// Any render or I/O failure unlinks the temporary file before returning.
pub(super) fn deliver_file<T>(
    file: &ResolvedFile,
    render: impl FnOnce(&mut io::BufWriter<fs::File>) -> Result<T, RenderError<io::Error>>,
) -> Result<T, IngestError> {
    write_atomic_with(&file.canonical_parent, file.canonical_path(), render)
}

fn render_stdout_to<W: Write>(out: &mut W, bytes: &[u8]) -> Result<(), IngestError> {
    match out.write_all(bytes).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(IngestError::sanitized_io(e.kind(), e.to_string())),
    }
}

/// Path of a temporary file, unlinked on drop unless persisted.
struct TempPath {
    path: PathBuf,
    armed: bool,
}

impl TempPath {
    /// Creates `.codefeed.{nanos}.{counter}.tmp` in `parent`. The name does not depend on the target,
    /// so its length stays within the filename limit for any output name.
    fn create(parent: &Path) -> Result<(Self, fs::File), IngestError> {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        Self::create_internal(parent, timestamp, &TEMP_FILE_COUNTER)
    }

    fn create_internal(
        parent: &Path,
        timestamp: u128,
        next_counter: &AtomicU64,
    ) -> Result<(Self, fs::File), IngestError> {
        loop {
            let counter = next_counter.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".codefeed.{timestamp}.{counter}.tmp"));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok((Self { path, armed: true }, file)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(IngestError::io_at(&path, &error)),
            }
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// Closes `file` and renames the temporary file over `target`. If the rename fails, the file
    /// stays armed and is unlinked on drop; on success, `Drop` becomes a no-op.
    fn persist(mut self, file: fs::File, target: &Path) -> Result<(), IngestError> {
        drop(file);
        fs::rename(&self.path, target).map_err(|err| IngestError::io_at(target, &err))?;
        self.armed = false;
        Ok(())
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Warning text for a failed parent-directory sync, or `None` when the sync succeeded.
#[cfg(unix)]
fn sync_warning(parent: &Path, synced: io::Result<()>) -> Option<String> {
    synced
        .err()
        .map(|err| sanitize_single_line(format!("warning: {}: {err}", parent.display())))
}

/// Replaces `output` atomically with bytes streamed by `render`, leaving the previous file intact
/// on failure.
///
/// # Errors
///
/// Returns [`IngestError::Domain`] when `render` fails with a domain error, or [`IngestError::Io`]
/// on create, write, sync, or rename failure; a post-rename parent-directory sync failure logs a
/// warning to stderr and succeeds.
fn write_atomic_with<T>(
    parent: &Path,
    output: &Path,
    render: impl FnOnce(&mut io::BufWriter<fs::File>) -> Result<T, RenderError<io::Error>>,
) -> Result<T, IngestError> {
    #[cfg(unix)]
    let existing_permissions = match fs::symlink_metadata(output) {
        Ok(metadata) if metadata.file_type().is_file() => Some(metadata.permissions()),
        Ok(_) => None,
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(IngestError::io_at(output, &error)),
    };

    let (temp, raw_file) = TempPath::create(parent)?;

    #[cfg(unix)]
    if let Some(permissions) = existing_permissions {
        raw_file
            .set_permissions(permissions)
            .map_err(|error| IngestError::io_at(temp.path(), &error))?;
    }

    let mut writer = io::BufWriter::new(raw_file);
    let result = match render(&mut writer) {
        Ok(value) => value,
        Err(err) => {
            let (raw_file, _) = writer.into_parts();
            drop(raw_file);
            return Err(match err {
                RenderError::Domain(domain) => IngestError::Domain(domain),
                RenderError::Sink(io_err) => IngestError::io_at(temp.path(), &io_err),
            });
        }
    };
    let file = writer
        .into_inner()
        .map_err(|err| IngestError::io_at(temp.path(), err.error()))?;
    file.sync_all()
        .map_err(|err| IngestError::io_at(temp.path(), &err))?;
    temp.persist(file, output)?;

    #[cfg(unix)]
    {
        let synced = fs::File::open(parent).and_then(|dir| dir.sync_all());
        if let Some(warning) = sync_warning(parent, synced) {
            write_stderr_line(&warning);
        }
    }

    Ok(result)
}

#[cfg(test)]
fn write_atomic(output: &Path, bytes: &[u8]) -> Result<(), IngestError> {
    write_atomic_with(output_parent_dir(output), output, |writer| {
        writer.write_all(bytes).map_err(RenderError::Sink)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::core::DomainError;
    use crate::shell::error::IngestError;
    use crate::shell::testing::{TempDirGuard, symlink_file};

    /// Writer whose every operation reports a closed pipe.
    struct BrokenPipeWriter;

    impl io::Write for BrokenPipeWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }
    }

    /// Counts leftover `.codefeed.*` temporary files in `root`.
    fn temp_file_count(root: &Path) -> io::Result<usize> {
        Ok(fs::read_dir(root)?
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(".codefeed."))
            .count())
    }

    /// Resolves a file target and returns the canonical path it will be written to.
    fn resolve_file(path: PathBuf) -> Result<PathBuf, IngestError> {
        let resolved = resolve(&OutputTarget::File(path))?;
        resolved.file().map_or_else(
            || unreachable!("a file target resolves to a file"),
            |file| Ok(file.canonical_path().to_path_buf()),
        )
    }

    #[test]
    fn resolve_output_target_rejects_invalid_paths() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("output_invalid_paths")?;
        let existing_dir = root.join("existing_subdir");
        fs::create_dir(&existing_dir)?;
        let file_parent = root.join("file.txt");
        fs::write(&file_parent, "not a directory")?;

        match resolve(&OutputTarget::File(
            root.join("missing_dir").join("out.txt"),
        )) {
            Err(IngestError::Io(err)) => {
                assert_eq!(err.kind(), io::ErrorKind::NotFound);
                assert!(
                    err.to_string().contains("missing_dir"),
                    "unexpected message: {err}"
                );
            }
            other => panic!("expected IngestError::Io(NotFound), got {other:?}"),
        }

        for (path, expected_fragment) in [
            (existing_dir, "output path is a directory"),
            (file_parent.join("out.txt"), "is not a directory"),
        ] {
            match resolve(&OutputTarget::File(path)) {
                Err(IngestError::Domain(DomainError::Usage(msg))) => {
                    assert!(
                        msg.contains(expected_fragment),
                        "expected {expected_fragment:?}, got: {msg}"
                    );
                }
                other => {
                    panic!("expected DomainError::Usage({expected_fragment:?}), got {other:?}")
                }
            }
        }

        let mut no_filename_cases = vec!["", ".", "..", "out/", "out/."];
        if cfg!(windows) {
            no_filename_cases.extend(["out\\", "out\\."]);
        }
        for raw in no_filename_cases {
            let err = resolve(&OutputTarget::File(PathBuf::from(raw))).unwrap_err();
            assert!(
                matches!(err, IngestError::Domain(DomainError::Usage(ref msg)) if msg.contains("no filename")),
                "expected no-filename error for {raw:?}, got {err:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn render_stdout_to_ignores_broken_pipe_and_reports_other_errors() {
        let mut writer = BrokenPipeWriter;
        assert!(render_stdout_to(&mut writer, b"test content").is_ok());

        let mut empty_sink = Vec::new();
        assert!(render_stdout_to(&mut empty_sink, b"").is_ok());
        assert_eq!(empty_sink, [] as [u8; 0]);

        let mut written = [0; 3];
        // A fixed-size slice accepts the prefix, then returns zero for the remaining bytes.
        let result = render_stdout_to(&mut written.as_mut_slice(), b"digest");
        assert_eq!(&written, b"dig");
        assert!(
            matches!(result, Err(IngestError::Io(err)) if err.kind() == io::ErrorKind::WriteZero)
        );
    }

    #[test]
    fn resolve_output_target_handles_stdout_and_file() -> Result<(), Box<dyn std::error::Error>> {
        assert!(resolve(&OutputTarget::Stdout)?.file().is_none());

        let root = TempDirGuard::new("output_target_test")?;
        let output = root.join("digest.txt");
        let resolved = resolve(&OutputTarget::File(output.clone()))?;
        assert_eq!(
            resolved.file().map(ResolvedFile::canonical_path),
            Some(output.as_path())
        );

        fs::create_dir_all(root.join("subdir"))?;
        fs::write(&output, "output")?;
        let canonical_output = fs::canonicalize(&output)?;

        let resolved = resolve_file(output)?;
        assert_eq!(resolved, canonical_output);

        let alias_output = root.join("subdir").join("..").join("digest.txt");
        let alias_resolved = resolve_file(alias_output)?;
        assert_eq!(alias_resolved, canonical_output);

        #[cfg(any(windows, target_os = "macos"))]
        {
            let cased_output = root.join("DIGEST.TXT");
            let cased_resolved = resolve_file(cased_output)?;
            assert_eq!(cased_resolved, canonical_output);

            let file_a = root.join("вывод.txt");
            fs::write(&file_a, "test")?;
            let resolved_non_ascii = resolve_file(root.join("ВЫВОД.TXT"))?;
            assert_eq!(resolved_non_ascii, fs::canonicalize(&file_a)?);
        }

        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[cfg_attr(
        windows,
        ignore = "creating a symlink on Windows requires Developer Mode or elevation"
    )]
    #[test]
    fn resolve_output_target_resolves_parent_and_preserves_symlink_leaf()
    -> Result<(), Box<dyn std::error::Error>> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let root = TempDirGuard::new("output_symlink_parent")?;
            let real_dir = root.join("real");
            fs::create_dir_all(&real_dir)?;
            let link_dir = root.join("link");
            symlink(&real_dir, &link_dir)?;

            let output_via_link = link_dir.join("digest.txt");
            let output_via_real = real_dir.join("digest.txt");
            fs::write(&output_via_real, "test")?;

            let resolved = resolve_file(output_via_link)?;
            let canonical_real = fs::canonicalize(&output_via_real)?;
            assert_eq!(resolved, canonical_real);
        }

        let root = TempDirGuard::new("output_symlink_leaf")?;
        let src_file = root.join("lib.rs");
        fs::write(&src_file, "original content")?;
        let out_link = root.join("out.txt");

        symlink_file(&src_file, &out_link)?;

        let resolved = resolve_file(out_link.clone())?;
        let canonical_src = fs::canonicalize(&src_file)?;
        assert_ne!(
            resolved, canonical_src,
            "resolved output must not follow the leaf symlink"
        );
        assert_eq!(resolved, out_link);
        Ok(())
    }

    #[test]
    fn atomic_write_ignores_stale_temporary_file_and_accepts_long_name()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("atomic")?;
        let output = root.join("digest.txt");
        fs::write(root.join(".codefeed.123.0.tmp"), "stale")?;
        write_atomic(&output, b"new")?;
        assert_eq!(fs::read(&output)?, b"new");
        assert_eq!(
            fs::read_to_string(root.join(".codefeed.123.0.tmp"))?,
            "stale"
        );

        let long_output = root.join("a".repeat(244));
        write_atomic(&long_output, b"new")?;
        assert_eq!(fs::read(&long_output)?, b"new");
        Ok(())
    }

    #[test]
    fn temp_path_cleans_up_on_scope_exit_and_panic() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("temp_path_cleanup")?;
        let temp_path = {
            let (temp, _file) = TempPath::create(&root)?;
            assert!(temp.path().exists());
            temp.path().to_path_buf()
        };
        assert!(
            !temp_path.exists(),
            "temporary file must be removed when its guard is dropped"
        );

        let panic_result = std::panic::catch_unwind(|| {
            let (_temp, mut file) = TempPath::create(&root).unwrap();
            let _ = file.write_all(b"partial");
            panic!("intentional panic during atomic write");
        });
        assert!(panic_result.is_err(), "operation should have panicked");
        assert_eq!(
            temp_file_count(&root)?,
            0,
            "temporary file should be cleaned up on panic unwinding"
        );
        Ok(())
    }

    #[test]
    fn write_atomic_fails_cleans_up_and_names_path() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("output_dir_test")?;
        let existing_dir = root.join("existing_subdir");
        fs::create_dir(&existing_dir)?;

        let result = write_atomic(&existing_dir, b"");
        assert!(
            result.is_err(),
            "write_atomic on directory target must fail"
        );

        assert_eq!(
            temp_file_count(&root)?,
            0,
            "temporary file must be unlinked on write_atomic failure"
        );

        let missing_output = root.join("missing").join("out.txt");
        let Err(err) = write_atomic(&missing_output, b"new") else {
            return Err("write into a missing directory must fail".into());
        };
        assert!(
            err.to_string().contains("missing"),
            "unexpected message: {err}"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            use std::os::unix::fs::symlink;

            let loop_a = root.join("loop_a");
            let loop_b = root.join("loop_b");
            symlink(&loop_b, &loop_a)?;
            symlink(&loop_a, &loop_b)?;

            write_atomic(&loop_a, b"replaced")?;
            assert_eq!(fs::read_to_string(&loop_a)?, "replaced");
            assert_eq!(
                temp_file_count(&root)?,
                0,
                "temporary file must be removed after replacing symlink loop"
            );

            let ro_root = TempDirGuard::new("atomic_failure")?;
            let ro_output = ro_root.join("digest.txt");
            fs::write(&ro_output, "previous")?;
            // A read-only directory rejects the temporary file, so the write fails before the rename.
            fs::set_permissions(&ro_root, fs::Permissions::from_mode(0o500))?;

            let ro_result = write_atomic(&ro_output, b"new");
            fs::set_permissions(&ro_root, fs::Permissions::from_mode(0o700))?;

            assert!(
                ro_result.is_err(),
                "write into a read-only directory must fail"
            );
            assert_eq!(fs::read_to_string(&ro_output)?, "previous");
        }
        Ok(())
    }

    #[test]
    fn write_atomic_with_cleans_up_and_preserves_target_on_render_error()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("atomic_render_err")?;
        let target = root.join("out.txt");
        fs::write(&target, b"previous")?;

        let domain_err = write_atomic_with(&root, &target, |writer| {
            writer.write_all(b"partial").map_err(RenderError::Sink)?;
            Err::<(), _>(RenderError::Domain(DomainError::output_too_large(1, &[])))
        });
        assert!(matches!(domain_err, Err(IngestError::Domain(_))));
        assert_eq!(fs::read(&target)?, b"previous");
        assert_eq!(temp_file_count(&root)?, 0);

        let sink_err = write_atomic_with(&root, &target, |writer| {
            writer.write_all(b"partial").map_err(RenderError::Sink)?;
            Err::<(), _>(RenderError::Sink(io::Error::other("disk full")))
        });
        assert!(matches!(sink_err, Err(IngestError::Io(_))));
        assert_eq!(fs::read(&target)?, b"previous");
        assert_eq!(temp_file_count(&root)?, 0);
        Ok(())
    }

    #[test]
    fn temp_path_create_retries_on_collision() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDirGuard::new("atomic_collision")?;
        let timestamp = 999_999_999;
        let counter = AtomicU64::new(0);
        let colliding_path = temp.join(format!(".codefeed.{timestamp}.0.tmp"));
        fs::write(&colliding_path, "pre-existing")?;

        let (guard, _file) = TempPath::create_internal(&temp, timestamp, &counter)?;
        let expected = temp.join(format!(".codefeed.{timestamp}.1.tmp"));
        assert_eq!(guard.path(), expected.as_path());
        assert!(guard.path().exists());
        assert_eq!(fs::read_to_string(&colliding_path)?, "pre-existing");
        assert_eq!(counter.load(Ordering::Relaxed), 2);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unix_atomic_write_preserves_target_permissions() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let root = TempDirGuard::new("output_permissions_test")?;
        let output = root.join("restricted.txt");

        fs::write(&output, "initial content")?;
        fs::set_permissions(&output, fs::Permissions::from_mode(0o600))?;

        write_atomic(&output, b"overwritten content")?;

        let metadata = fs::metadata(&output)?;
        assert_eq!(
            metadata.permissions().mode() & 0o777,
            0o600,
            "permissions must remain 0600 after overwrite"
        );
        assert_eq!(fs::read_to_string(&output)?, "overwritten content");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn sync_warning_reports_only_failed_directory_syncs() {
        let parent = Path::new("/var/data");
        assert_eq!(sync_warning(parent, Ok(())), None);

        let warning = sync_warning(parent, Err(io::Error::other("fsync rejected")))
            .expect("failed sync yields a warning");
        assert_eq!(warning, "warning: /var/data: fsync rejected");
    }
}
