//! Local directory collection: sorted walk, bounded reads, and in-order selection.
//!
//! - **Walk (`walk`):** Which entries are candidates, how their paths are classified, and `.gitignore` loading.
//! - **Ordered Pipeline:** Producer walks in sorted order and emits slots; workers read concurrently
//!   over `LOCAL_CHANNEL_CAPACITY`-bounded `sync_channel`s; main thread settles in `cmp_path` order.
//! - **FCIS Invariant:** Workers perform I/O and `fs::symlink_metadata` checks inside
//!   `std::thread::scope`, keeping pure `Selector` accumulation on the main thread.
//! - **Determinism & Cancellation:** Reports the first walk-order failure. Errors or budget
//!   overflows set `AtomicBool` to short-circuit reads; dropping the receiver unblocks sends.

mod walk;

use std::fs;
use std::io;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Mutex, PoisonError};

use crate::core::error::DomainError;
use crate::core::path::Candidate;
use crate::core::policy::{ExcludePatterns, LOCAL_CHANNEL_CAPACITY, Limits, MAX_LOCAL_WORKERS};
use crate::core::selector::{CollectionResult, Selector};
use crate::core::source::Subpath;
use crate::shell::io::{IngestError, io_error_at, read_capped_into};
use crate::shell::local::walk::Walk;

/// Collects files from a local directory root, excluding the output file if located inside it.
///
/// A producer thread walks in sorted order, workers read file bodies concurrently, and the calling
/// thread settles results in that same order, so `Selector` observes candidates in `cmp_path` order.
pub(super) fn collect(
    root: &Path,
    subpath: Option<&Subpath>,
    output: Option<&Path>,
    exclude: &ExcludePatterns,
    limits: Limits,
) -> Result<CollectionResult, IngestError> {
    let canonical_root = validate_root(root)?;
    let label = repository_name(&canonical_root).to_string();
    let selector = collect_with_selector(
        &canonical_root,
        subpath,
        output,
        exclude,
        limits,
        Selector::with_limits(limits),
    )?;

    Ok(selector.finish(label, None)?)
}

/// Digest label for a local repository root: its final path segment, or `root` when that is
/// missing or not UTF-8. `Path::file_name` never yields an empty name.
#[must_use]
fn repository_name(root: &Path) -> &str {
    root.file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("root")
}

fn validate_root(root: &Path) -> Result<PathBuf, DomainError> {
    let root_display = root.display();
    let canonical = fs::canonicalize(root)
        .map_err(|error| DomainError::invalid_source(format!("{root_display} ({error})")))?;
    if !canonical.is_dir() {
        let display = canonical.display();
        return Err(DomainError::invalid_source(format!(
            "{display} is not a directory"
        )));
    }
    Ok(canonical)
}

/// Outcome of reading one queued regular file on a worker thread.
#[derive(Debug)]
enum ReadOutcome {
    /// No longer a regular file (e.g. symlink or directory) at metadata check.
    NotRegular,
    /// Unavailable at metadata, open, or read, or declared size over `MAX_FILE_SIZE`.
    Skipped,
    /// Bounded read of at most `MAX_FILE_SIZE + 1` bytes.
    Bytes(Vec<u8>),
}

/// The worker's read outcome for one regular file.
type WorkerReply = Result<ReadOutcome, IngestError>;

/// One regular file queued for a worker. The worker answers once on `reply`.
struct Job {
    entry_path: PathBuf,
    reply: SyncSender<WorkerReply>,
}

/// One walk entry in walk order: decided on the producer thread, or waiting for a worker.
type Slot = Result<Candidate<Receiver<WorkerReply>>, IngestError>;

/// Walks `root` in sorted order and settles each candidate into `selector` in that order.
fn collect_with_selector(
    root: &Path,
    subpath: Option<&Subpath>,
    output: Option<&Path>,
    exclude: &ExcludePatterns,
    limits: Limits,
    selector: Selector,
) -> Result<Selector, IngestError> {
    let aborted = AtomicBool::new(false);
    let walker = Walk::new(root, subpath, output, exclude, &aborted, limits)?;
    let (job_tx, job_rx) = sync_channel::<Job>(LOCAL_CHANNEL_CAPACITY);
    let jobs = Mutex::new(job_rx);
    let (slot_tx, slot_rx) = sync_channel::<Slot>(LOCAL_CHANNEL_CAPACITY);
    let max_file_size = limits.max_file_size;
    std::thread::scope(|s| {
        for _ in 0..local_worker_count(std::thread::available_parallelism()) {
            s.spawn(|| run_worker(&jobs, &aborted, |path| read_candidate(path, max_file_size)));
        }
        // Senders move into the producer, so they drop before the workers are joined.
        s.spawn(move || {
            let jobs = job_tx;
            let slots = slot_tx;
            for entry in walker {
                let slot = dispatch(entry, &jobs);
                let fatal = slot.is_err();
                if slots.send(slot).is_err() || fatal {
                    break;
                }
            }
        });

        // Consuming `slot_rx` via `into_iter` drops the receiver as soon as `try_fold` exits,
        // disconnecting the slot channel on early error and unblocking the producer.
        let result = slot_rx.into_iter().try_fold(selector, settle);
        if result.is_err() {
            aborted.store(true, Ordering::Relaxed);
        }
        result
    })
}

/// Only storable candidates need a worker; errors and unstorable paths settle in place.
fn dispatch(entry: Result<Candidate<PathBuf>, IngestError>, jobs: &SyncSender<Job>) -> Slot {
    match entry? {
        Candidate::Unstorable => Ok(Candidate::Unstorable),
        Candidate::Valid(path, entry_path) => {
            let (reply, pending) = sync_channel(1);
            let job = Job { entry_path, reply };
            jobs.send(job).map_err(|_| worker_stopped())?;
            Ok(Candidate::Valid(path, pending))
        }
    }
}

/// Answers jobs until the job channel closes. After an abort, workers drop remaining queued jobs
/// without touching the filesystem or replying (the receiver is already gone), draining the queue quickly.
fn run_worker(
    jobs: &Mutex<Receiver<Job>>,
    aborted: &AtomicBool,
    read: impl Fn(&Path) -> WorkerReply,
) {
    loop {
        // The statement drops the receiver lock before any file I/O.
        let job = jobs.lock().unwrap_or_else(PoisonError::into_inner).recv();
        let Ok(job) = job else { break };
        if aborted.load(Ordering::Relaxed) {
            continue;
        }
        // The settling side may already have stopped after an error; the reply is then unused.
        let _ = job.reply.send(read(&job.entry_path));
    }
}

fn worker_stopped() -> IngestError {
    IngestError::Io(io::Error::other("local read worker stopped"))
}

/// Waits for one slot's reply and settles its candidate into `selector`.
fn settle(selector: Selector, slot: Slot) -> Result<Selector, IngestError> {
    match slot? {
        Candidate::Unstorable => Ok(selector.admit_unstorable()),
        Candidate::Valid(path, reply) => {
            match reply.recv().unwrap_or_else(|_| Err(worker_stopped()))? {
                ReadOutcome::NotRegular => Ok(selector),
                ReadOutcome::Skipped => Ok(selector.admit_file(path)?.settle(None)?),
                ReadOutcome::Bytes(bytes) => Ok(selector.admit_file(path)?.settle(Some(&bytes))?),
            }
        }
    }
}

/// Read worker count: available cores capped at `MAX_LOCAL_WORKERS`, or 1 when unknown.
fn local_worker_count(available: io::Result<NonZeroUsize>) -> usize {
    available.map_or(1, |cores| cores.get().min(MAX_LOCAL_WORKERS))
}

/// Reads one regular file's metadata and body. `Ok(ReadOutcome::NotRegular)` when the entry is a
/// symlink or non-file (no longer a regular file); `Err` aborts the run. A file unavailable at
/// metadata, open, or read (`is_unavailable_file`) or over `MAX_FILE_SIZE_USIZE` is
/// [`ReadOutcome::Skipped`].
fn read_candidate(entry_path: &Path, max_file_size: u64) -> WorkerReply {
    let meta = match fs::symlink_metadata(entry_path) {
        Ok(m) => m,
        // Unlinked or locked after discovery: the selector counts it as skipped.
        Err(err) if is_unavailable_file(&err) => {
            return Ok(ReadOutcome::Skipped);
        }
        Err(err) => return Err(io_error_at(entry_path, &err)),
    };

    if !meta.is_file() {
        return Ok(ReadOutcome::NotRegular);
    }

    if meta.len() > max_file_size {
        return Ok(ReadOutcome::Skipped);
    }
    let capacity = usize::try_from(meta.len()).unwrap_or(0);

    let file = match fs::File::open(entry_path) {
        Ok(f) => f,
        Err(err) if is_unavailable_file(&err) => return Ok(ReadOutcome::Skipped),
        Err(err) => return Err(io_error_at(entry_path, &err)),
    };
    let mut buf = Vec::with_capacity(capacity);
    match read_capped_into(file, max_file_size.saturating_add(1), &mut buf) {
        Ok(()) => Ok(ReadOutcome::Bytes(buf)),
        Err(err) if is_unavailable_file(&err) => Ok(ReadOutcome::Skipped),
        Err(err) => Err(io_error_at(entry_path, &err)),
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

    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::thread;
    use std::time::Duration;

    use tar::EntryType;

    #[cfg(any(windows, target_os = "macos"))]
    use crate::core::config::{DigestFormat, OutputTarget, RunConfig};
    use crate::core::path::{AdmittedDir, classify_leaf};
    use crate::core::policy::MAX_FILE_SIZE_USIZE;
    #[cfg(any(windows, target_os = "macos"))]
    use crate::core::source::Source;
    #[cfg(any(windows, target_os = "macos"))]
    use crate::shell::ingest;
    use crate::shell::remote::archive;
    use crate::shell::testing::{TempDirGuard, gzip_tarball};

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

    #[test]
    fn repository_name_falls_back_to_root() {
        assert_eq!(repository_name(Path::new("a/codefeed")), "codefeed");
        assert_eq!(repository_name(Path::new("/")), "root");
        #[cfg(windows)]
        assert_eq!(repository_name(Path::new("C:\\")), "root");
        assert_eq!(repository_name(Path::new("a/..")), "root");
        assert_eq!(repository_name(Path::new("")), "root");
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let path = Path::new(std::ffi::OsStr::from_bytes(b"a/\xff"));
            assert_eq!(repository_name(path), "root");
        }
    }

    fn collect_default(root: &Path) -> Result<CollectionResult, IngestError> {
        collect(
            root,
            None,
            None,
            &ExcludePatterns::default(),
            Limits::default(),
        )
    }

    #[test]
    fn user_exclusions_select_the_same_files_locally_and_from_an_archive()
    -> Result<(), Box<dyn std::error::Error>> {
        let oversized = vec![b'x'; MAX_FILE_SIZE_USIZE + 1];
        let entries: [(&str, &[u8]); 13] = [
            ("src/main.rs", b"fn main() {}"),
            ("src/app.log", b"log"),
            ("src/keep.log", b"keep"),
            // Binary body under an excluded dir verifies excluded entries are not counted as skipped.
            ("build/out.txt", b"\0\x01\x02"),
            ("build/keep.log", b"pruned"),
            ("lib/build/x.txt", b"x"),
            ("top", b"anchored"),
            ("lib/top", b"nested"),
            (".hidden", b"hidden"),
            ("Cargo.lock", b"[lockfile]"),
            (".env", b"SECRET=true"),
            ("oversized.txt", oversized.as_slice()),
            ("data.bin", b"\0\x01"),
        ];
        let exclude = ExcludePatterns::new(["build/", "*.log"])?
            .try_combine(ExcludePatterns::new(["!keep.log", "/top"])?)?;

        let root = TempDirGuard::new("differential_exclude")?;
        for (path, body) in entries {
            let file = root.join(path);
            fs::create_dir_all(file.parent().ok_or("entry has a parent")?)?;
            fs::write(file, body)?;
        }
        let local = collect(&root, None, None, &exclude, Limits::default())?;

        let names: Vec<String> = entries
            .iter()
            .map(|(path, _)| format!("repo-root/{path}"))
            .collect();
        let tar_entries: Vec<(&str, &[u8], EntryType)> = names
            .iter()
            .zip(entries)
            .map(|(name, (_, body))| (name.as_str(), body, EntryType::Regular))
            .collect();
        let tarball = gzip_tarball(&tar_entries);
        let remote = archive::collect(
            tarball.as_slice(),
            "owner/repo",
            None,
            None,
            &exclude,
            Limits::default(),
        )?;

        let local_paths: Vec<&str> = local.files.iter().map(|f| f.path).collect();
        let remote_paths: Vec<&str> = remote.files.iter().map(|f| f.path).collect();
        assert_eq!(local_paths, vec!["lib/top", "src/keep.log", "src/main.rs"]);
        assert_eq!(local_paths, remote_paths);
        assert_eq!(local.skipped, 2, "data.bin and oversized.txt are skipped");
        assert_eq!(local.skipped, remote.skipped);
        Ok(())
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
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link)?;
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&target, &link)?;

        let res = collect_default(&root)?;
        assert_eq!(res.files.len(), 1, "only the regular target is collected");
        assert_eq!(res.skipped, 0);

        let dir_root = TempDirGuard::new("dir_links")?;
        let real = dir_root.join("real");
        fs::create_dir(&real)?;
        fs::write(real.join("x.txt"), "x")?;
        symlink_dir(&real, dir_root.join("link"))?;
        symlink_dir(Path::new(".."), dir_root.join("loop"))?;

        let dir = dir_root.to_path_buf();
        let dir_res = run_with_timeout(move || collect_default(&dir))?;
        let paths: Vec<&str> = dir_res.files.iter().map(|f| f.path).collect();
        assert_eq!(paths, vec!["real/x.txt"]);
        assert_eq!(dir_res.skipped, 0);

        let base = TempDirGuard::new("symlinked_root")?;
        let real_repo = base.join("real_repo");
        fs::create_dir(&real_repo)?;
        fs::write(real_repo.join("x.txt"), "x")?;
        let alias = base.join("alias");
        symlink_dir(&real_repo, &alias)?;

        let root_res = run_with_timeout(move || collect_default(&alias))?;
        let root_paths: Vec<&str> = root_res.files.iter().map(|f| f.path).collect();
        assert_eq!(root_paths, vec!["x.txt"]);
        assert_eq!(
            root_res.label, "real_repo",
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

        assert_eq!(res.files.len(), 1, "only the regular file is a candidate");
        assert_eq!(res.skipped, 0, "special files are dropped in the walk");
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
        let paths: Vec<&str> = collection.files.iter().map(|f| f.path).collect();

        assert_eq!(collection.files.len(), 2);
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
            DigestFormat::Text,
        ))?;
        let digest = fs::read_to_string(root.join("DIGEST.TXT"))?;

        assert_eq!(report.included_files, 1);
        assert!(!digest.contains("previous output"));
        assert!(digest.contains("FILE: source.txt"));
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
        assert_eq!(res.files.len(), 1);
        assert_eq!(res.skipped, 1);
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
        assert_eq!(res.files.len(), 1);
        assert_eq!(res.skipped, 1);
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
            matches!(&err, IngestError::Io(io_err) if io_err.kind() == io::ErrorKind::InvalidInput),
            "expected IngestError::Io with ErrorKind::InvalidInput, got: {err:?}"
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
        let paths: Vec<&str> = collection.files.iter().map(|f| f.path).collect();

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

        assert_eq!(collection.files.len(), 0);
        assert_eq!(collection.skipped, 2);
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
            Err(IngestError::Domain(DomainError::InvalidSource(detail)))
                if detail.contains("does_not_exist")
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
            read_candidate(&exact, crate::core::policy::MAX_FILE_SIZE)?,
            ReadOutcome::Bytes(bytes) if bytes.len() == MAX_FILE_SIZE_USIZE
        ));
        assert!(matches!(
            read_candidate(&over, crate::core::policy::MAX_FILE_SIZE)?,
            ReadOutcome::Skipped
        ));
        assert!(matches!(
            read_candidate(&kib, crate::core::policy::MAX_FILE_SIZE)?,
            ReadOutcome::Bytes(bytes) if bytes == kib_payload
        ));
        // Unlinked after discovery is unavailable, not an abort.
        assert!(matches!(
            read_candidate(&missing, crate::core::policy::MAX_FILE_SIZE)?,
            ReadOutcome::Skipped
        ));
        let sub = root.join("subdir");
        fs::create_dir(&sub)?;
        assert!(matches!(
            read_candidate(&sub, crate::core::policy::MAX_FILE_SIZE)?,
            ReadOutcome::NotRegular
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
            read_candidate(&fifo, crate::core::policy::MAX_FILE_SIZE)
                .map(|obs| matches!(obs, ReadOutcome::NotRegular))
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

        let selector = collect_with_selector(
            &root,
            None,
            None,
            &ExcludePatterns::default(),
            Limits::default(),
            Selector::with_limits(Limits::default()),
        )?;
        let arrived: Vec<String> = selector
            .finish("test".into(), None)?
            .files
            .iter()
            .map(|file| file.path.to_owned())
            .collect();

        let mut expected = arrived.clone();
        expected.sort_by(|a, b| a.split('/').cmp(b.split('/')));
        assert_eq!(arrived.len(), 52);
        assert_eq!(arrived, expected);
        Ok(())
    }

    fn full_selector() -> Selector {
        use crate::core::policy::MAX_FILE_COUNT;

        let mut selector = Selector::with_limits(Limits::default());
        for index in 0..MAX_FILE_COUNT {
            let name = format!("pad_{index}");
            let Ok(Some(Candidate::Valid(path, ()))) = classify_leaf(
                &AdmittedDir::root(),
                name.as_bytes(),
                &ExcludePatterns::default(),
                crate::core::policy::MAX_PATH_DEPTH,
            ) else {
                unreachable!();
            };
            selector = selector.admit_file(path).unwrap().settle(None).unwrap();
        }
        selector
    }

    #[test]
    fn earlier_candidate_error_wins_over_later_walk_error() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = TempDirGuard::new("ordered_candidate_error")?;
        fs::write(root.join("a.txt"), "first")?;
        fs::create_dir(root.join("z"))?;
        fs::write(root.join("z/.gitignore"), b"\xff")?;

        let run = |fail_first| {
            let selector = if fail_first {
                full_selector()
            } else {
                Selector::with_limits(Limits::default())
            };
            collect_with_selector(
                &root,
                None,
                None,
                &ExcludePatterns::default(),
                Limits::default(),
                selector,
            )
        };
        assert!(
            matches!(run(false), Err(IngestError::Io(err)) if err.kind() == io::ErrorKind::InvalidData)
        );
        assert!(matches!(
            run(true),
            Err(IngestError::Domain(DomainError::CandidateLimitExceeded(_)))
        ));
        Ok(())
    }

    #[test]
    fn early_abort_disconnects_and_joins_when_queue_overflows()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("early_abort")?;
        for file_index in 0..(LOCAL_CHANNEL_CAPACITY + 10) {
            fs::write(root.join(format!("file_{file_index:03}.txt")), "content")?;
        }

        let err = collect_with_selector(
            &root,
            None,
            None,
            &ExcludePatterns::default(),
            Limits::default(),
            full_selector(),
        );
        assert!(err.is_err());
        Ok(())
    }

    #[test]
    fn worker_releases_lock_and_respects_abort() {
        let (job_tx, job_rx) = sync_channel(1);
        let jobs = Mutex::new(job_rx);
        let (reply, pending) = sync_channel(1);
        let entry_path = PathBuf::from("test.txt");
        assert!(job_tx.send(Job { entry_path, reply }).is_ok());
        drop(job_tx);
        run_worker(&jobs, &AtomicBool::new(false), |_| {
            assert!(jobs.try_lock().is_ok());
            Ok(ReadOutcome::NotRegular)
        });
        assert!(matches!(pending.recv(), Ok(Ok(ReadOutcome::NotRegular))));

        let (abort_tx, abort_rx) = sync_channel(1);
        let abort_jobs = Mutex::new(abort_rx);
        let (abort_reply, abort_pending) = sync_channel(1);
        assert!(
            abort_tx
                .send(Job {
                    entry_path: PathBuf::from("test.txt"),
                    reply: abort_reply,
                })
                .is_ok()
        );
        drop(abort_tx);
        run_worker(&abort_jobs, &AtomicBool::new(true), |_| {
            panic!("must not read after abort");
        });
        assert!(abort_pending.recv().is_err());
    }

    #[test]
    fn local_worker_count_caps_and_defaults() {
        let cores = |n: usize| NonZeroUsize::new(n).unwrap();
        assert_eq!(local_worker_count(Ok(cores(64))), MAX_LOCAL_WORKERS);
        assert_eq!(local_worker_count(Ok(cores(4))), 4);
        assert_eq!(local_worker_count(Err(io::Error::other("unknown"))), 1);
    }

    #[test]
    fn dispatch_and_settle_handle_errors_and_disconnections() {
        let (job_tx, job_rx) = sync_channel(1);
        drop(job_rx);

        let walk_err = IngestError::Io(io::Error::other("walk failed"));
        let slot = dispatch(Err(walk_err), &job_tx);
        assert!(slot.is_err());

        let res = settle(Selector::with_limits(Limits::default()), slot);
        assert!(res.is_err());

        let Ok(Some(Candidate::Valid(valid_path, ()))) = classify_leaf(
            &AdmittedDir::root(),
            b"test.txt",
            &ExcludePatterns::default(),
            crate::core::policy::MAX_PATH_DEPTH,
        ) else {
            unreachable!();
        };
        let candidate = Candidate::Valid(valid_path.clone(), PathBuf::from("test.txt"));
        let slot = dispatch(Ok(candidate), &job_tx);
        assert!(slot.is_err());
        let res = settle(Selector::with_limits(Limits::default()), slot);
        assert!(res.is_err());

        let (reply_tx, reply_rx) = sync_channel(1);
        drop(reply_tx);
        let res = settle(
            Selector::with_limits(Limits::default()),
            Ok(Candidate::Valid(valid_path.clone(), reply_rx)),
        );
        assert!(res.is_err());

        let (reply_tx, reply_rx) = sync_channel(1);
        reply_tx.send(Ok(ReadOutcome::NotRegular)).unwrap();
        let res = settle(
            Selector::with_limits(Limits::default()),
            Ok(Candidate::Valid(valid_path.clone(), reply_rx)),
        )
        .unwrap();
        let result = res.finish("t".into(), None).unwrap();
        assert_eq!(result.files.len(), 0);
        assert_eq!(result.skipped, 0);

        let (reply_tx, reply_rx) = sync_channel(1);
        reply_tx.send(Ok(ReadOutcome::Skipped)).unwrap();
        let res = settle(
            Selector::with_limits(Limits::default()),
            Ok(Candidate::Valid(valid_path, reply_rx)),
        )
        .unwrap();
        let result = res.finish("t".into(), None).unwrap();
        assert_eq!(result.files.len(), 0);
        assert_eq!(result.skipped, 1);

        let Ok(Some(Candidate::Unstorable)) = classify_leaf(
            &AdmittedDir::root(),
            b"\xff",
            &ExcludePatterns::default(),
            crate::core::policy::MAX_PATH_DEPTH,
        ) else {
            unreachable!();
        };
        let unstorable = dispatch(Ok(Candidate::Unstorable), &job_tx);
        assert!(matches!(unstorable, Ok(Candidate::Unstorable)));
        let res = settle(Selector::with_limits(Limits::default()), unstorable).unwrap();
        let result = res.finish("t".into(), None).unwrap();
        assert_eq!(result.files.len(), 0);
        assert_eq!(result.skipped, 1);
    }
}
