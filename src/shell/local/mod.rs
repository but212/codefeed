//! Local directory collection: sorted walk, bounded reads, and in-order selection.
//!
//! - **Walk (`walk`):** Which entries are candidates, how their paths are classified, and `.gitignore` loading.
//! - **Ordered Pipeline:** Producer walks in sorted order and emits slots bounded by
//!   `SequenceWindow` (`LOCAL_CHANNEL_CAPACITY`); workers read concurrently; main thread settles
//!   in `cmp_path` order.
//! - **FCIS Invariant:** Workers perform I/O and `fs::symlink_metadata` checks inside
//!   `std::thread::scope`, keeping pure `Selector` accumulation on the main thread.
//! - **Determinism & Cancellation:** Reports the first walk-order failure. Errors or budget
//!   overflows close `SequenceWindow` to short-circuit walks and reads.

mod walk;

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Condvar, Mutex, PoisonError};

use crate::core::path::NormalizedPath;
use crate::core::path::Subpath;
use crate::core::policy::{ExcludePatterns, Limits};
use crate::core::selector::{Collection, NulFreeBuf, Selector};
use crate::shell::error::IngestError;
use crate::shell::local::walk::{Walk, WalkEntry, validate_root};
use crate::shell::output::ResolvedFile;

/// Maximum in-flight sequence span `[next_seq, next_seq + limit)` in the local pipeline.
const LOCAL_CHANNEL_CAPACITY: usize = 64;
/// Maximum concurrent local file readers; fewer available cores use fewer workers.
const MAX_LOCAL_WORKERS: usize = 12;
/// Bytes read per chunk while scanning a candidate body for an early NUL (binary) stop.
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// Tracks the settled `next_seq` cursor and shutdown flag, blocking the producer when
/// `seq - next_seq >= limit`.
///
/// Guarantees that queued jobs, in-flight worker buffers, result-channel items, and out-of-order
/// `pending` slots stay strictly bounded by `limit` even if `next_seq` stalls on slow I/O.
struct SequenceWindow {
    limit: usize,
    closed: AtomicBool,
    next_seq: Mutex<usize>,
    changed: Condvar,
}

impl SequenceWindow {
    const fn new(limit: usize) -> Self {
        Self {
            limit,
            closed: AtomicBool::new(false),
            next_seq: Mutex::new(0),
            changed: Condvar::new(),
        }
    }

    /// Blocks until `seq` falls inside the active window `[next_seq, next_seq + limit)`.
    /// Returns `false` if the window was closed by an early abort.
    fn acquire(&self, seq: usize) -> bool {
        let mut next_seq = self.next_seq.lock().unwrap_or_else(PoisonError::into_inner);
        while !self.closed.load(Ordering::Relaxed) && seq.saturating_sub(*next_seq) >= self.limit {
            next_seq = self
                .changed
                .wait(next_seq)
                .unwrap_or_else(PoisonError::into_inner);
        }
        !self.closed.load(Ordering::Relaxed)
    }

    /// Advances the settled sequence cursor and wakes the producer.
    fn advance(&self, next_seq: usize) {
        let mut guard = self.next_seq.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = next_seq;
        self.changed.notify_one();
    }

    /// Closes the window on abort or completion so a blocked producer wakes immediately.
    fn close(&self) {
        // Hold the cursor lock across the store so `acquire` cannot observe `false` and then sleep.
        let _guard = self.next_seq.lock().unwrap_or_else(PoisonError::into_inner);
        self.closed.store(true, Ordering::Relaxed);
        self.changed.notify_all();
    }
}

/// Digest label for a local repository root: its final path segment, or `"root"` when that is
/// missing or not UTF-8. `Path::file_name` never yields an empty name.
#[must_use]
fn repo_name(root: &Path) -> &str {
    root.file_name().and_then(OsStr::to_str).unwrap_or("root")
}

/// Collects files from a local directory root, excluding the output file if located inside it.
///
/// A producer thread walks in sorted order, workers read file bodies concurrently, and the calling
/// thread settles results in that same order, so `Selector` observes candidates in `cmp_path` order.
pub(super) fn collect(
    root: &Path,
    subpath: Option<&Subpath>,
    output: Option<&ResolvedFile>,
    exclude: &ExcludePatterns,
    limits: Limits,
) -> Result<Collection, IngestError> {
    let canonical_root = validate_root(root)?;
    let label = repo_name(&canonical_root).to_string();
    let window = SequenceWindow::new(LOCAL_CHANNEL_CAPACITY);
    let mut walker = Walk::new(
        &canonical_root,
        subpath,
        output,
        exclude,
        &window.closed,
        limits,
    )?;
    let max_file_size = limits.max_file_size;
    let worker_count =
        std::thread::available_parallelism().map_or(1, |cores| cores.get().min(MAX_LOCAL_WORKERS));
    let selector = if worker_count <= 1 {
        let mut chunk = Vec::new();
        walker.try_fold(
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
        )?
    } else {
        let (job_tx, job_rx) = channel::<Job>();
        let jobs = Mutex::new(job_rx);
        let (result_tx, result_rx) = channel::<SeqSlot>();
        std::thread::scope(|s| {
            struct CloseOnDrop<'a>(&'a SequenceWindow);
            impl Drop for CloseOnDrop<'_> {
                fn drop(&mut self) {
                    self.0.close();
                }
            }
            let _close_window = CloseOnDrop(&window);
            let jobs = &jobs;
            let window = &window;
            for _ in 0..worker_count {
                let results = result_tx.clone();
                s.spawn(move || {
                    struct CloseOnPanic<'a>(&'a SequenceWindow);
                    impl Drop for CloseOnPanic<'_> {
                        fn drop(&mut self) {
                            if std::thread::panicking() {
                                self.0.close();
                            }
                        }
                    }
                    let _guard = CloseOnPanic(window);
                    run_worker(jobs, &window.closed, &results, |path, chunk| {
                        read_candidate(path, max_file_size, chunk)
                    });
                });
            }
            // Senders move into the producer, so they drop before the workers are joined.
            s.spawn(move || {
                let jobs = job_tx;
                let results = result_tx;
                for (seq, entry) in walker.enumerate() {
                    if !window.acquire(seq) {
                        break;
                    }
                    if let Some(slot) = dispatch(entry, &jobs, seq) {
                        let fatal = matches!(slot.kind, SlotKind::Failed(_));
                        if results.send(slot).is_err() || fatal {
                            break;
                        }
                    }
                }
            });

            // Consuming `result_rx` via `into_iter` drops the receiver as soon as `try_fold` exits,
            // disconnecting the result channel on early error and unblocking the producer/workers.
            let mut next_seq = 0;
            let mut pending = std::collections::BTreeMap::new();
            let result: Result<Selector, IngestError> =
                result_rx
                    .into_iter()
                    .try_fold(Selector::with_limits(limits), |selector, slot| {
                        let updated = settle_ordered(selector, slot, &mut next_seq, &mut pending)?;
                        window.advance(next_seq);
                        Ok(updated)
                    });
            result
        })?
    };

    Ok(selector.finish(label, None, subpath.cloned())?)
}

/// Outcome of reading one queued regular file on a worker thread.
#[derive(Debug)]
enum ReadOutcome {
    /// No longer a regular file (e.g. symlink or directory) at metadata check.
    NotRegular,
    /// Unavailable at metadata, open, or read, or declared size over `MAX_FILE_SIZE`.
    Skipped,
    /// Bounded NUL-free read of at most `MAX_FILE_SIZE + 1` bytes.
    Bytes(NulFreeBuf),
}

/// One regular file queued for a worker, stamped with its walk-order sequence number and
/// normalized path (echoed back with the outcome for order restoration).
struct Job {
    seq: usize,
    path: NormalizedPath,
    entry_path: PathBuf,
}

/// One walk entry in walk order with a single error variant.
struct SeqSlot {
    seq: usize,
    kind: SlotKind,
}

enum SlotKind {
    /// Unstorable path counted outside storable budgets.
    Unstorable,
    /// Fatal walk, dispatch, or worker error.
    Failed(IngestError),
    /// Regular-file read outcome for `seq`.
    Read {
        path: NormalizedPath,
        outcome: ReadOutcome,
    },
}

/// Only storable candidates need a worker; errors and unstorable paths settle in place. Returns
/// `None` for storable entries (their outcome arrives on the shared result channel).
fn dispatch(
    entry: Result<WalkEntry, IngestError>,
    jobs: &Sender<Job>,
    seq: usize,
) -> Option<SeqSlot> {
    match entry {
        Err(err) => Some(SeqSlot {
            seq,
            kind: SlotKind::Failed(err),
        }),
        Ok(WalkEntry::Unstorable) => Some(SeqSlot {
            seq,
            kind: SlotKind::Unstorable,
        }),
        Ok(WalkEntry::Valid { path, entry_path }) => {
            let job = Job {
                seq,
                path,
                entry_path,
            };
            if jobs.send(job).is_err() {
                return Some(SeqSlot {
                    seq,
                    kind: SlotKind::Failed(IngestError::sanitized_io(
                        io::ErrorKind::Other,
                        "local read worker stopped".into(),
                    )),
                });
            }
            None
        }
    }
}

/// Answers jobs until the job channel closes, reporting outcomes on the shared result channel.
/// After an abort, workers drop remaining queued jobs without touching the filesystem (the main
/// receiver is already gone), draining the queue quickly.
fn run_worker(
    jobs: &Mutex<Receiver<Job>>,
    aborted: &AtomicBool,
    results: &Sender<SeqSlot>,
    read: impl Fn(&Path, &mut [u8]) -> Result<ReadOutcome, IngestError>,
) {
    // Reused across every job on this worker thread; allocated lazily on the first non-aborted job.
    let mut chunk = Vec::new();
    loop {
        // The statement drops the receiver lock before any file I/O.
        let job = jobs.lock().unwrap_or_else(PoisonError::into_inner).recv();
        let Ok(job) = job else { break };
        if aborted.load(Ordering::Relaxed) {
            continue;
        }
        if chunk.is_empty() {
            chunk.resize(READ_CHUNK_BYTES, 0);
        }
        let kind = match read(&job.entry_path, &mut chunk) {
            Ok(outcome) => SlotKind::Read {
                path: job.path,
                outcome,
            },
            Err(err) => SlotKind::Failed(err),
        };
        // The settling side may already have stopped after an error; the outcome is then unused.
        let _ = results.send(SeqSlot { seq: job.seq, kind });
    }
}

/// Settles one stamped slot, restoring walk order by buffering out-of-order arrivals in `pending`.
fn settle_ordered(
    selector: Selector,
    slot: SeqSlot,
    next_seq: &mut usize,
    pending: &mut std::collections::BTreeMap<usize, SlotKind>,
) -> Result<Selector, IngestError> {
    if slot.seq != *next_seq {
        pending.insert(slot.seq, slot.kind);
        return Ok(selector);
    }
    *next_seq += 1;
    let mut selector = settle(selector, slot.kind)?;
    while let Some(next) = pending.remove(next_seq) {
        *next_seq += 1;
        selector = settle(selector, next)?;
    }
    Ok(selector)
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
        ReadOutcome::Bytes(bytes) => Ok(selector.admit(path)?.observe_nul_free(Some(&bytes))?),
    }
}

/// Settles one in-order slot's candidate into `selector`.
fn settle(selector: Selector, kind: SlotKind) -> Result<Selector, IngestError> {
    match kind {
        SlotKind::Failed(error) => Err(error),
        SlotKind::Unstorable => Ok(selector.admit_unstorable()),
        SlotKind::Read { path, outcome } => apply_read(selector, path, outcome),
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
    let mut buf = NulFreeBuf::with_capacity(0);
    match read_body_checked(&mut file, max_file_size, &mut buf, chunk) {
        Ok(true) => Ok(ReadOutcome::Bytes(buf)),
        Ok(false) => Ok(ReadOutcome::Skipped),
        Err(err) => map_body_io_err(&err),
    }
}

/// Reads at most `max_bytes + 1` bytes from `reader` into `buf` using caller-supplied `chunk`
/// scratch space, stopping immediately at the first NUL byte. Returns `true` when the body was
/// consumed (or the cap reached) without a NUL; `false` when a NUL was found, meaning the body is
/// binary and should be dropped by the caller.
///
/// Deliberate trade-off: stopping at the first NUL means I/O errors in the unread tail are never
/// observed, so a binary file whose tail fails to read is reported as skipped instead of aborting
/// the run (see `context.md` § 3.2 and `CHANGELOG.md`).
fn read_body_checked<R: io::Read>(
    reader: R,
    max_bytes: u64,
    buf: &mut NulFreeBuf,
    chunk: &mut [u8],
) -> io::Result<bool> {
    let mut reader = reader.take(max_bytes.saturating_add(1));
    loop {
        match reader.read(chunk) {
            Ok(0) => return Ok(true),
            Ok(n) => {
                if !buf.push_checked(&chunk[..n]) {
                    return Ok(false);
                }
            }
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

    #[cfg(any(windows, target_os = "macos"))]
    use crate::core::config::{OutputTarget, RunConfig};
    use crate::core::error::DomainError;
    use crate::core::policy::MAX_FILE_SIZE_USIZE;
    #[cfg(any(windows, target_os = "macos"))]
    use crate::core::source::Source;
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
        read_candidate(path, crate::core::policy::MAX_FILE_SIZE, &mut chunk)
    }

    fn observe_text(buf: &NulFreeBuf) -> String {
        let collection = Selector::with_limits(Limits::default())
            .admit(crate::core::normalized_path("f.txt"))
            .unwrap()
            .observe_nul_free(Some(buf))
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
        let mut buf = NulFreeBuf::with_capacity(0);
        let mut chunk = vec![0u8; READ_CHUNK_BYTES];
        let complete = read_body_checked(
            &mut counting,
            crate::core::policy::MAX_FILE_SIZE,
            &mut buf,
            &mut chunk,
        )?;
        assert!(!complete, "a NUL body must be reported as binary");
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
        let mut buf = NulFreeBuf::with_capacity(0);
        let mut chunk = vec![0u8; READ_CHUNK_BYTES];
        assert!(read_body_checked(
            file,
            crate::core::policy::MAX_FILE_SIZE,
            &mut buf,
            &mut chunk,
        )?);
        assert_eq!(observe_text(&buf).as_bytes(), body);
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
    fn early_abort_disconnects_and_joins_when_queue_overflows()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("early_abort")?;
        for file_index in 0..(LOCAL_CHANNEL_CAPACITY + 10) {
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
    fn worker_releases_lock_and_respects_abort() {
        let (job_tx, job_rx) = channel();
        let jobs = Mutex::new(job_rx);
        let (results, results_rx) = channel::<SeqSlot>();
        let path = crate::core::normalized_path("test.txt");
        assert!(
            job_tx
                .send(Job {
                    seq: 0,
                    path: path.clone(),
                    entry_path: PathBuf::from("test.txt"),
                })
                .is_ok()
        );
        drop(job_tx);
        run_worker(&jobs, &AtomicBool::new(false), &results, |_, _| {
            assert!(jobs.try_lock().is_ok());
            Ok(ReadOutcome::NotRegular)
        });
        assert!(matches!(
            results_rx.recv(),
            Ok(SeqSlot {
                seq: 0,
                kind: SlotKind::Read {
                    outcome: ReadOutcome::NotRegular,
                    ..
                },
            })
        ));

        let (abort_tx, abort_rx) = channel();
        let abort_jobs = Mutex::new(abort_rx);
        let (abort_results, _abort_results_rx) = channel::<SeqSlot>();
        assert!(
            abort_tx
                .send(Job {
                    seq: 0,
                    path,
                    entry_path: PathBuf::from("test.txt"),
                })
                .is_ok()
        );
        drop(abort_tx);
        run_worker(
            &abort_jobs,
            &AtomicBool::new(true),
            &abort_results,
            |_, _| {
                panic!("must not read after abort");
            },
        );
    }

    #[test]
    fn dispatch_and_settle_handle_errors_and_disconnections() {
        let (job_tx, job_rx) = channel();
        drop(job_rx);

        let walk_err = IngestError::sanitized_io(io::ErrorKind::Other, "walk failed".into());
        let slot = dispatch(Err(walk_err), &job_tx, 0).expect("error entry has a slot");
        assert!(matches!(slot.kind, SlotKind::Failed(_)));
        let res = settle(Selector::with_limits(Limits::default()), slot.kind);
        assert!(res.is_err());

        let valid_path = crate::core::normalized_path("test.txt");
        let entry = WalkEntry::Valid {
            path: valid_path.clone(),
            entry_path: PathBuf::from("test.txt"),
        };
        let slot =
            dispatch(Ok(entry), &job_tx, 1).expect("disconnected jobs produce a failure slot");
        assert!(matches!(slot.kind, SlotKind::Failed(_)));
        let res = settle(Selector::with_limits(Limits::default()), slot.kind);
        assert!(res.is_err());

        // Out-of-order arrivals are buffered and settled once their sequence turns arrive.
        let mut next_seq = 0;
        let mut pending = std::collections::BTreeMap::new();
        let selector = Selector::with_limits(Limits::default());
        let selector = settle_ordered(
            selector,
            SeqSlot {
                seq: 2,
                kind: SlotKind::Read {
                    path: valid_path.clone(),
                    outcome: ReadOutcome::Skipped,
                },
            },
            &mut next_seq,
            &mut pending,
        )
        .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(next_seq, 0);
        let selector = settle_ordered(
            selector,
            SeqSlot {
                seq: 0,
                kind: SlotKind::Unstorable,
            },
            &mut next_seq,
            &mut pending,
        )
        .unwrap();
        assert_eq!(next_seq, 1);
        let selector = settle_ordered(
            selector,
            SeqSlot {
                seq: 1,
                kind: SlotKind::Read {
                    path: valid_path,
                    outcome: ReadOutcome::NotRegular,
                },
            },
            &mut next_seq,
            &mut pending,
        )
        .unwrap();
        assert_eq!(next_seq, 3);
        assert!(pending.is_empty());
        let result = selector.finish("t".into(), None, None).unwrap();
        assert_eq!(result.len(), 0);
        assert_eq!(result.skipped(), 2);

        // A failed slot propagates once it becomes the next in order.
        let mut next_seq = 0;
        let mut pending = std::collections::BTreeMap::new();
        let err = settle_ordered(
            Selector::with_limits(Limits::default()),
            SeqSlot {
                seq: 0,
                kind: SlotKind::Failed(IngestError::sanitized_io(
                    io::ErrorKind::Other,
                    "boom".into(),
                )),
            },
            &mut next_seq,
            &mut pending,
        );
        assert!(err.is_err());
        assert_eq!(next_seq, 1);
    }

    #[test]
    fn sequence_window_blocks_beyond_limit_and_wakes_on_advance_or_close() {
        let window = std::sync::Arc::new(SequenceWindow::new(2));
        assert!(window.acquire(0));
        assert!(window.acquire(1));

        let blocked = std::sync::Arc::clone(&window);
        let (done_tx, done_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let ok = blocked.acquire(2);
            let _ = done_tx.send(ok);
        });
        assert!(
            matches!(
                done_rx.recv_timeout(Duration::from_millis(50)),
                Err(RecvTimeoutError::Timeout)
            ),
            "seq 2 must wait while next_seq is 0 and limit is 2"
        );
        window.advance(1);
        assert!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        handle.join().unwrap();

        let closed_waiter = std::sync::Arc::clone(&window);
        let handle = thread::spawn(move || closed_waiter.acquire(10));
        window.close();
        assert!(!handle.join().unwrap());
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
