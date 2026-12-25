//! Local directory collection: sorted walk, bounded sequential reads, and in-order selection.
//!
//! - **Walk (`walk`):** Which entries are candidates, how their paths are classified, and `.gitignore` loading.
//! - **Sequential Settlement:** Walks in sorted order, reads each candidate body bounded by
//!   `limits.max_file_size + 1` into a single reused chunk buffer, and settles directly into
//!   `Selector` in `cmp_path` order without threads, channels, or reorder buffers.

mod walk;

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::path::Path;

use crate::core::{
    Collection, ExcludePatterns, Limits, NormalizedPath, NulFreeBuf, Selector, Subpath,
};
use crate::shell::error::IngestError;
use crate::shell::local::walk::{Walk, WalkEntry, validate_root};
use crate::shell::output::ResolvedFile;

/// Bytes read per chunk while scanning a candidate body for an early NUL (binary) stop.
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// Digest label for a local repository root: its final path segment, or `"root"` when that is
/// missing or not UTF-8. `Path::file_name` never yields an empty name.
#[must_use]
fn repo_name(root: &Path) -> &str {
    root.file_name().and_then(OsStr::to_str).unwrap_or("root")
}

/// Collects files from a local directory root, excluding the output file if located inside it.
///
/// Walks and reads candidates sequentially in sorted order, settling directly into `Selector`
/// in `cmp_path` order.
pub(super) fn collect(
    root: &Path,
    subpath: Option<&Subpath>,
    output: Option<&ResolvedFile>,
    exclude: &ExcludePatterns,
    limits: Limits,
) -> Result<Collection, IngestError> {
    let canonical_root = validate_root(root)?;
    let label = repo_name(&canonical_root).to_string();
    let mut walker = Walk::new(&canonical_root, subpath, output, exclude, limits)?;
    let max_file_size = limits.max_file_size;
    let mut chunk = Vec::new();
    let selector = walker.try_fold(
        Selector::with_limits(limits),
        |selector, entry| -> Result<Selector, IngestError> {
            match entry? {
                WalkEntry::Unstorable => Ok(selector.admit_unstorable()),
                WalkEntry::Valid { path, entry_path } => {
                    if chunk.is_empty() {
                        chunk.resize(READ_CHUNK_BYTES, 0);
                    }
                    let outcome = read_candidate(&entry_path, max_file_size, &mut chunk)?;
                    apply_read(selector, path, outcome)
                }
            }
        },
    )?;

    Ok(selector.finish(label, None, subpath.cloned())?)
}

/// Outcome of reading one regular file.
#[derive(Debug)]
enum ReadOutcome {
    /// No longer a regular file (e.g. symlink or directory) at metadata check.
    NotRegular,
    /// Unavailable at metadata, open, or read, or declared size over `MAX_FILE_SIZE`.
    Skipped,
    /// Bounded NUL-free read of at most `MAX_FILE_SIZE + 1` bytes.
    Bytes(NulFreeBuf),
}

/// Applies one candidate's read outcome to `selector`.
fn apply_read(
    selector: Selector,
    path: NormalizedPath,
    outcome: ReadOutcome,
) -> Result<Selector, IngestError> {
    match outcome {
        ReadOutcome::NotRegular => Ok(selector),
        ReadOutcome::Skipped => Ok(selector.admit(path)?.observe(None)?),
        ReadOutcome::Bytes(bytes) => Ok(selector.admit(path)?.observe_nul_free(&bytes)?),
    }
}

/// Reads one regular file's metadata and body. `Ok(ReadOutcome::NotRegular)` when the entry is a
/// symlink or non-file (no longer a regular file); `Err` aborts the run. A file unavailable at
/// metadata, open, or read (`is_unavailable_file`) or over `max_file_size` is
/// [`ReadOutcome::Skipped`].
fn read_candidate(
    entry_path: &Path,
    max_file_size: u64,
    chunk: &mut [u8],
) -> Result<ReadOutcome, IngestError> {
    let meta = match fs::symlink_metadata(entry_path) {
        Ok(m) => m,
        // Unlinked or locked after discovery: the selector counts it as skipped.
        Err(err) if is_unavailable_file(&err) => {
            return Ok(ReadOutcome::Skipped);
        }
        Err(err) => return Err(IngestError::io_at(entry_path, &err)),
    };

    if !meta.is_file() {
        return Ok(ReadOutcome::NotRegular);
    }

    if meta.len() > max_file_size {
        return Ok(ReadOutcome::Skipped);
    }

    let map_body_io_err = |err: &io::Error| match err {
        err if err.kind() == io::ErrorKind::IsADirectory => Ok(ReadOutcome::NotRegular),
        err if is_unavailable_file(err) => Ok(ReadOutcome::Skipped),
        err => Err(IngestError::io_at(entry_path, err)),
    };

    let mut file = match fs::File::open(entry_path) {
        Ok(f) => f,
        Err(err) => return map_body_io_err(&err),
    };
    match read_body_checked(&mut file, max_file_size, chunk) {
        Ok(Some(buf)) => Ok(ReadOutcome::Bytes(buf)),
        Ok(None) => Ok(ReadOutcome::Skipped),
        Err(err) => map_body_io_err(&err),
    }
}

/// Reads at most `max_bytes + 1` bytes from `reader` into a [`NulFreeBuf`] using caller-supplied
/// `chunk` scratch space, stopping immediately at the first NUL byte. Returns `Ok(Some(buf))`
/// when the body was consumed (or the cap reached) without a NUL; `Ok(None)` when a NUL was found,
/// meaning the body is binary and was discarded.
///
/// Deliberate trade-off: stopping at the first NUL means I/O errors in the unread tail are never
/// observed, so a binary file whose tail fails to read is reported as skipped instead of aborting
/// the run (see `context.md` § 3.2 and `CHANGELOG.md`).
fn read_body_checked<R: io::Read>(
    reader: R,
    max_bytes: u64,
    chunk: &mut [u8],
) -> io::Result<Option<NulFreeBuf>> {
    let mut reader = reader.take(max_bytes.saturating_add(1));
    let mut buf = NulFreeBuf::new();
    loop {
        match reader.read(chunk) {
            Ok(0) => return Ok(Some(buf)),
            Ok(n) => match buf.push_checked(&chunk[..n]) {
                Some(next) => buf = next,
                None => return Ok(None),
            },
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

/// Errors that make one file unavailable without invalidating the walk. Applied at metadata, open,
/// and read; any other error fails the run.
fn is_unavailable_file(err: &io::Error) -> bool {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
    ) || (cfg!(windows)
        && matches!(
            err.raw_os_error(),
            Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::Read;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::thread;
    use std::time::Duration;

    use crate::core::{DomainError, MAX_FILE_SIZE_USIZE, normalized_path};
    #[cfg(any(windows, target_os = "macos"))]
    use crate::core::{OutputTarget, RunConfig, Source};
    use crate::shell::error::IngestError;
    #[cfg(any(windows, target_os = "macos"))]
    use crate::shell::ingest;
    use crate::shell::testing::{TempDirGuard, symlink_file};

    /// Upper bound for [`run_with_timeout`]. Generous, so a slow runner never trips it.
    const HANG_TIMEOUT: Duration = Duration::from_secs(30);

    /// Runs `f` on a helper thread and fails if it does not return within [`HANG_TIMEOUT`]. This is
    /// a hang detector only: it turns a regression that blocks (for example, opening a FIFO) into a
    /// failure.
    fn run_with_timeout<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(HANG_TIMEOUT) {
            Ok(value) => value,
            Err(RecvTimeoutError::Timeout) => {
                panic!("operation did not return within {HANG_TIMEOUT:?}")
            }
            Err(RecvTimeoutError::Disconnected) => {
                panic!("operation panicked on its helper thread")
            }
        }
    }

    /// Creates a named pipe at `path` with the `mkfifo` utility; fails if it cannot be created.
    #[cfg(unix)]
    fn make_fifo(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
        let status = std::process::Command::new("mkfifo").arg(path).status()?;
        if !status.success() {
            return Err(format!("mkfifo {} failed: {status}", path.display()).into());
        }
        Ok(())
    }

    fn collect_default(root: &Path) -> Result<Collection, IngestError> {
        collect(
            root,
            None,
            None,
            &ExcludePatterns::default(),
            Limits::default(),
        )
    }

    fn read_candidate_default(path: &Path) -> Result<ReadOutcome, IngestError> {
        let mut chunk = vec![0u8; READ_CHUNK_BYTES];
        read_candidate(path, Limits::default().max_file_size, &mut chunk)
    }

    fn observe_text(buf: &NulFreeBuf) -> String {
        let collection = Selector::with_limits(Limits::default())
            .admit(normalized_path("f.txt"))
            .unwrap()
            .observe_nul_free(buf)
            .unwrap()
            .finish("f".into(), None, None)
            .unwrap();
        collection.iter().next().unwrap().content.to_owned()
    }

    #[cfg(any(unix, windows))]
    #[cfg_attr(
        windows,
        ignore = "creating a symlink on Windows requires Developer Mode or elevation"
    )]
    #[test]
    fn symlink_policy_ignores_inner_links_and_follows_root()
    -> Result<(), Box<dyn std::error::Error>> {
        #[cfg(unix)]
        use std::os::unix::fs::symlink as symlink_dir;
        #[cfg(windows)]
        use std::os::windows::fs::symlink_dir;

        let root = TempDirGuard::new("symlink_test")?;
        let target = root.join("target.txt");
        let link = root.join("link.txt");
        fs::write(&target, "content")?;
        symlink_file(&target, &link)?;

        let res = collect_default(&root)?;
        assert_eq!(res.len(), 1, "only the regular target is collected");
        assert_eq!(res.skipped(), 0);

        let dir_root = TempDirGuard::new("dir_links")?;
        let real = dir_root.join("real");
        fs::create_dir(&real)?;
        fs::write(real.join("x.txt"), "x")?;
        symlink_dir(&real, dir_root.join("link"))?;
        symlink_dir(Path::new(".."), dir_root.join("loop"))?;

        let dir = dir_root.to_path_buf();
        let dir_res = run_with_timeout(move || collect_default(&dir))?;
        let paths: Vec<&str> = dir_res.iter().map(|f| f.path).collect();
        assert_eq!(paths, vec!["real/x.txt"]);
        assert_eq!(dir_res.skipped(), 0);

        let base = TempDirGuard::new("symlinked_root")?;
        let real_repo = base.join("real_repo");
        fs::create_dir(&real_repo)?;
        fs::write(real_repo.join("x.txt"), "x")?;
        let alias = base.join("alias");
        symlink_dir(&real_repo, &alias)?;

        let root_res = run_with_timeout(move || collect_default(&alias))?;
        let root_paths: Vec<&str> = root_res.iter().map(|f| f.path).collect();
        assert_eq!(root_paths, vec!["x.txt"]);
        assert_eq!(
            root_res.label(),
            "real_repo",
            "label is the canonical target basename"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn fifo_and_socket_are_not_candidates() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::net::UnixListener;

        // Short label: the socket path must fit the platform's `sun_path` limit.
        let root = TempDirGuard::new("sf")?;
        fs::write(root.join("a.txt"), "content")?;
        make_fifo(&root.join("pipe"))?;
        let _socket = UnixListener::bind(root.join("sock"))?;

        let dir = root.to_path_buf();
        let res = run_with_timeout(move || collect_default(&dir))?;

        assert_eq!(res.len(), 1, "only the regular file is a candidate");
        assert_eq!(res.skipped(), 0, "special files are dropped in the walk");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn preserves_distinct_unix_paths() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("path_encoding")?;
        fs::create_dir_all(root.join("a"))?;
        fs::write(root.join("a\\b.txt"), "backslash")?;
        fs::write(root.join("a").join("b.txt"), "slash")?;

        let collection = collect_default(&root)?;
        let paths: Vec<&str> = collection.iter().map(|f| f.path).collect();

        assert_eq!(collection.len(), 2);
        assert!(paths.contains(&"a\\b.txt"));
        assert!(paths.contains(&"a/b.txt"));
        Ok(())
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn excludes_output_case_insensitively() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("output_case")?;
        fs::write(root.join("source.txt"), "source")?;
        fs::write(root.join("digest.txt"), "previous output")?;
        let output = root.join("DIGEST.TXT");

        let report = ingest(&RunConfig::new(
            Source::Local(root.to_path_buf()),
            OutputTarget::File(output),
        ))?;
        let digest = fs::read_to_string(root.join("DIGEST.TXT"))?;

        assert_eq!(report.included_files, 1);
        assert!(!digest.contains("previous output"));
        assert!(digest.contains("FILE: source.txt"));
        Ok(())
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn subpath_case_insensitive_excludes_output_and_applies_ancestor_gitignore()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("subpath_case")?;
        fs::create_dir_all(root.join("Src"))?;
        fs::write(root.join("Src/a.txt"), "source")?;
        fs::write(root.join("Src/digest.txt"), "previous output")?;
        fs::write(root.join("Src/ignored.txt"), "ignored")?;
        fs::write(root.join(".gitignore"), "Src/ignored.txt\n")?;

        let mut config = RunConfig::new(
            Source::Local(root.to_path_buf()),
            OutputTarget::File(root.join("src/digest.txt")),
        );
        config.subpath = Some(Subpath::new("src").unwrap());

        let report = ingest(&config)?;
        let digest = fs::read_to_string(root.join("Src/digest.txt"))?;

        assert_eq!(report.included_files, 1);
        assert!(digest.contains("FILE: a.txt"));
        assert!(!digest.contains("previous output"));
        assert!(!digest.contains("ignored"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_directory_fails_fast_with_path_context() -> Result<(), Box<dyn std::error::Error>>
    {
        use std::os::unix::fs::PermissionsExt;

        let root = TempDirGuard::new("unreadable_dir")?;
        let locked = ["a_locked", "b_locked"].map(|name| root.join(name));
        for dir in &locked {
            fs::create_dir(dir)?;
            fs::write(dir.join("file.txt"), "content")?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o0000))?;
        }

        let res = collect_default(&root);

        // Restore permissions so TempDirGuard can clean up
        for dir in &locked {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o0755));
        }

        let err = res.unwrap_err();
        assert!(
            matches!(&err, IngestError::Io(io_err) if io_err.kind() == std::io::ErrorKind::PermissionDenied),
            "expected IngestError::Io with ErrorKind::PermissionDenied, got: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("a_locked") && !msg.contains("b_locked"),
            "first directory in walk order must be reported alone, got: {msg}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_file_is_counted_as_skipped() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let root = TempDirGuard::new("unreadable_file")?;
        let locked = root.join("a.txt");
        fs::write(&locked, "secret")?;
        fs::write(root.join("b.txt"), "visible")?;
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o0000))?;

        let res = collect_default(&root)?;
        assert_eq!(res.len(), 1);
        assert_eq!(res.skipped(), 1);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn locked_file_is_counted_as_skipped() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::windows::fs::OpenOptionsExt;

        let root = TempDirGuard::new("locked_file")?;
        let locked = root.join("a.txt");
        fs::write(&locked, "secret")?;
        fs::write(root.join("b.txt"), "visible")?;
        let _guard = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked)?;

        let res = collect_default(&root)?;
        assert_eq!(res.len(), 1);
        assert_eq!(res.skipped(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn gitignore_fifo_fails_the_run() -> Result<(), Box<dyn std::error::Error>> {
        // A FIFO is neither a regular file nor a directory, so its rules cannot be read. Opening it would
        // block, so the run must fail on its metadata and name `.gitignore`.
        let root = TempDirGuard::new("gitignore_fifo")?;
        make_fifo(&root.join(".gitignore"))?;
        fs::write(root.join("a.txt"), "a")?;

        let dir = root.to_path_buf();
        let err = run_with_timeout(move || collect_default(&dir)).unwrap_err();
        assert!(
            matches!(&err, IngestError::Domain(DomainError::InvalidMetadata(_))),
            "expected DomainError::InvalidMetadata, got: {err:?}"
        );
        assert!(err.to_string().contains(".gitignore"), "got: {err}");
        Ok(())
    }

    #[test]
    fn does_not_apply_dot_ignore_files() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("dot_ignore")?;
        fs::write(root.join(".ignore"), "important.txt\n")?;
        fs::write(root.join("important.txt"), "important")?;

        let collection = collect_default(&root)?;
        let paths: Vec<&str> = collection.iter().map(|f| f.path).collect();

        assert_eq!(paths, vec!["important.txt"]);
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn skips_non_utf8_paths() -> Result<(), Box<dyn std::error::Error>> {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let root = TempDirGuard::new("invalid_paths")?;
        fs::write(root.join(".gitignore"), "!*\n")?;
        fs::create_dir(root.join(".hidden"))?;
        fs::write(
            root.join(".hidden")
                .join(OsString::from_vec(b"c\x82".to_vec())),
            "c",
        )?;
        fs::write(root.join(OsString::from_vec(b"a\x80".to_vec())), "a")?;
        fs::write(root.join(OsString::from_vec(b"b\x81".to_vec())), "b")?;

        let collection = collect_default(&root)?;

        assert_eq!(collection.len(), 0);
        assert_eq!(collection.skipped(), 2);
        Ok(())
    }

    #[test]
    fn validate_root_rejects_regular_file() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("root_not_dir")?;
        let file = root.join("file.txt");
        fs::write(&file, "hello")?;
        let err = validate_root(&file).unwrap_err();
        assert!(err.to_string().contains("is not a directory"));

        let missing = root.join("does_not_exist");
        assert!(matches!(
            collect_default(&missing),
            Err(IngestError::Domain(DomainError::InvalidSource(detail))) if detail.contains("does_not_exist")
        ));
        Ok(())
    }

    #[test]
    fn read_candidate_caps_and_reports_unavailable() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("read_candidate_caps")?;
        let exact = root.join("exact.txt");
        let over = root.join("over.txt");
        let kib = root.join("kib.txt");
        let missing = root.join("missing.txt");
        let kib_payload = vec![b'y'; 64 * 1024];
        fs::write(&exact, vec![b'x'; MAX_FILE_SIZE_USIZE])?;
        fs::write(&over, vec![b'x'; MAX_FILE_SIZE_USIZE + 1])?;
        fs::write(&kib, &kib_payload)?;

        // Exact-limit file is read in full; one byte over the limit is skipped at metadata.
        assert!(matches!(
            read_candidate_default(&exact)?,
            ReadOutcome::Bytes(bytes) if observe_text(&bytes).len() == MAX_FILE_SIZE_USIZE
        ));
        assert!(matches!(
            read_candidate_default(&over)?,
            ReadOutcome::Skipped
        ));
        assert!(matches!(
            read_candidate_default(&kib)?,
            ReadOutcome::Bytes(bytes) if observe_text(&bytes).as_bytes() == kib_payload
        ));
        // Unlinked after discovery is unavailable, not an abort.
        assert!(matches!(
            read_candidate_default(&missing)?,
            ReadOutcome::Skipped
        ));
        let sub = root.join("subdir");
        fs::create_dir(&sub)?;
        assert!(matches!(
            read_candidate_default(&sub)?,
            ReadOutcome::NotRegular
        ));
        Ok(())
    }

    /// Counts bytes pulled from an inner reader so tests can assert short-circuit reads.
    struct CountingReader<R> {
        inner: R,
        count: usize,
    }

    impl<R: Read> Read for CountingReader<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.count += n;
            Ok(n)
        }
    }

    #[test]
    fn read_body_checked_stops_at_first_nul() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("binary_short_circuit")?;
        let path = root.join("blob.bin");
        // A NUL-free prefix, the first NUL, then a long tail that must never be read.
        let prefix = 64 * 1024;
        let mut data = vec![b'a'; prefix];
        data.push(0);
        data.extend(std::iter::repeat_n(b'b', 512 * 1024));
        fs::write(&path, &data)?;

        let file = fs::File::open(&path)?;
        let mut counting = CountingReader {
            inner: file,
            count: 0,
        };
        let mut chunk = vec![0u8; READ_CHUNK_BYTES];
        let buf = read_body_checked(&mut counting, Limits::default().max_file_size, &mut chunk)?;
        assert!(buf.is_none(), "a NUL body must be reported as binary");
        assert!(
            counting.count < data.len(),
            "must not read past the first NUL (read {} of {} bytes)",
            counting.count,
            data.len()
        );
        assert!(
            counting.count <= prefix + READ_CHUNK_BYTES,
            "read too far: {} bytes",
            counting.count
        );
        Ok(())
    }

    #[test]
    fn read_body_checked_reads_complete_text_bodies() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("text_read_full")?;
        let path = root.join("article.txt");
        let body = b"plain text, no NUL bytes";
        fs::write(&path, body)?;
        let file = fs::File::open(&path)?;
        let mut chunk = vec![0u8; READ_CHUNK_BYTES];
        let buf = read_body_checked(file, Limits::default().max_file_size, &mut chunk)?
            .expect("text body must be accepted");
        assert_eq!(observe_text(&buf).as_bytes(), body);
        Ok(())
    }

    #[test]
    fn read_body_checked_retries_on_interrupted() -> Result<(), Box<dyn std::error::Error>> {
        struct InterruptedOnce<'a> {
            interrupted: bool,
            rest: &'a [u8],
        }
        impl Read for InterruptedOnce<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                let n = self.rest.len().min(buf.len());
                buf[..n].copy_from_slice(&self.rest[..n]);
                self.rest = &self.rest[n..];
                Ok(n)
            }
        }

        let reader = InterruptedOnce {
            interrupted: false,
            rest: b"hello",
        };
        let mut chunk = vec![0u8; READ_CHUNK_BYTES];
        let buf = read_body_checked(reader, Limits::default().max_file_size, &mut chunk)?
            .expect("interrupted read should retry and succeed");
        assert_eq!(observe_text(&buf), "hello");
        Ok(())
    }

    #[test]
    fn read_candidate_skips_binary_body_at_first_nul() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("binary_candidate")?;
        let path = root.join("blob.bin");
        let mut data = vec![b'x'; 128 * 1024];
        data.push(0);
        fs::write(&path, data)?;
        assert!(matches!(
            read_candidate_default(&path),
            Ok(ReadOutcome::Skipped)
        ));
        Ok(())
    }

    #[test]
    fn unavailable_errors_skip_others_fail() {
        let cases = [
            (io::Error::from(io::ErrorKind::NotFound), true),
            (io::Error::from(io::ErrorKind::PermissionDenied), true),
            (io::Error::from_raw_os_error(32), cfg!(windows)),
            (io::Error::from_raw_os_error(33), cfg!(windows)),
            (io::Error::other("disk failure"), false),
        ];
        for (err, expected) in cases {
            assert_eq!(is_unavailable_file(&err), expected, "{err:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_candidate_skips_fifo_without_opening() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("read_candidate_fifo")?;
        let fifo = root.join("pipe");
        make_fifo(&fifo)?;

        let is_not_regular = run_with_timeout(move || {
            read_candidate_default(&fifo).map(|obs| matches!(obs, ReadOutcome::NotRegular))
        });
        assert!(is_not_regular?, "a FIFO is not a candidate");
        Ok(())
    }

    #[test]
    fn candidates_arrive_in_path_order() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("candidate_order")?;
        for dir in ["b_dir", "a_dir", "src-test", "src", "src/nested"] {
            fs::create_dir_all(root.join(dir))?;
            for file_index in 0..10 {
                fs::write(
                    root.join(dir).join(format!("file_{file_index:02}.txt")),
                    "content",
                )?;
            }
        }
        fs::write(root.join("B.txt"), "content")?;
        fs::write(root.join("src.rs"), "content")?;

        let collection = collect(
            &root,
            None,
            None,
            &ExcludePatterns::default(),
            Limits::default(),
        )?;
        let arrived: Vec<String> = collection.iter().map(|file| file.path.to_owned()).collect();

        let mut expected = arrived.clone();
        expected.sort_by(|a, b| a.split('/').cmp(b.split('/')));
        assert_eq!(arrived.len(), 52);
        assert_eq!(arrived, expected);
        Ok(())
    }

    #[test]
    fn earlier_candidate_error_wins_over_later_walk_error() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = TempDirGuard::new("ordered_candidate_error")?;
        fs::write(root.join("a.txt"), "first")?;
        fs::create_dir(root.join("z"))?;
        fs::write(root.join("z/.gitignore"), b"\xff")?;

        let run = |fail_first| {
            let limits = if fail_first {
                Limits {
                    max_file_count: 0,
                    ..Limits::default()
                }
            } else {
                Limits::default()
            };
            collect(&root, None, None, &ExcludePatterns::default(), limits)
        };
        assert!(matches!(
            run(false),
            Err(IngestError::Domain(DomainError::InvalidMetadata(_)))
        ));
        assert!(matches!(
            run(true),
            Err(IngestError::Domain(DomainError::CandidateLimitExceeded(_)))
        ));
        Ok(())
    }

    #[test]
    fn early_abort_stops_when_file_count_limit_is_exceeded()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("early_abort")?;
        for file_index in 0..2 {
            fs::write(root.join(format!("file_{file_index:03}.txt")), "content")?;
        }

        let err = collect(
            &root,
            None,
            None,
            &ExcludePatterns::default(),
            Limits {
                max_file_count: 0,
                ..Limits::default()
            },
        );
        assert!(err.is_err());
        Ok(())
    }

    #[test]
    fn repo_name_falls_back_to_root() {
        assert_eq!(repo_name(Path::new("a/codefeed")), "codefeed");
        assert_eq!(repo_name(Path::new("/")), "root");
        #[cfg(windows)]
        assert_eq!(repo_name(Path::new("C:\\")), "root");
        assert_eq!(repo_name(Path::new("a/..")), "root");
        assert_eq!(repo_name(Path::new("")), "root");
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let path = Path::new(std::ffi::OsStr::from_bytes(b"a/\xff"));
            assert_eq!(repo_name(path), "root");
        }
    }
}
