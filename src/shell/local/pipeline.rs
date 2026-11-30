//! Order-preserving parallel collection: a sorted producer, read workers, in-order settlement.
//!
//! - **Ordered Pipeline:** Producer walks in sorted order and emits slots; workers read concurrently
//!   over `LOCAL_CHANNEL_CAPACITY`-bounded `sync_channel`s; main thread settles in `cmp_path` order.
//! - **FCIS Invariant:** Workers perform I/O and `fs::symlink_metadata` checks inside
//!   `std::thread::scope`, keeping pure `Selector` accumulation on the main thread.
//! - **Determinism & Cancellation:** Reports the first walk-order failure. Errors or budget
//!   overflows set `AtomicBool` to short-circuit reads; dropping the receiver unblocks sends.

use std::fs;
use std::io::{self, Read};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Mutex, PoisonError};

use super::walk::Walk;
use crate::core::path::Candidate;
use crate::core::policy::{
    ExcludePatterns, LOCAL_CHANNEL_CAPACITY, MAX_FILE_SIZE, MAX_FILE_SIZE_USIZE, MAX_LOCAL_WORKERS,
};
use crate::core::selector::Selector;
use crate::shell::error::{IngestError, io_error_at};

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

/// Walks `root` in sorted order and settles each candidate into a new `Selector` in that order.
pub(super) fn collect_candidates(
    root: &Path,
    output: Option<&Path>,
    exclude: &ExcludePatterns,
) -> Result<Selector, IngestError> {
    fold_candidates(
        root,
        output,
        exclude,
        Selector::new(),
        |selector, candidate| match candidate {
            Candidate::Unstorable(path) => Ok(selector.admit_unstorable(path)?),
            Candidate::Valid(path, bytes) => {
                Ok(selector.admit_file(path)?.settle(bytes.as_deref())?)
            }
        },
    )
}

/// Walks `root` in sorted order and folds each candidate through `step` in that order.
fn fold_candidates<T>(
    root: &Path,
    output: Option<&Path>,
    exclude: &ExcludePatterns,
    init: T,
    mut step: impl FnMut(T, Candidate<Option<Vec<u8>>>) -> Result<T, IngestError>,
) -> Result<T, IngestError> {
    let aborted = AtomicBool::new(false);
    let walker = Walk::new(root, output, exclude, &aborted)?;
    let (job_tx, job_rx) = sync_channel::<Job>(LOCAL_CHANNEL_CAPACITY);
    let jobs = Mutex::new(job_rx);
    let (slot_tx, slot_rx) = sync_channel::<Slot>(LOCAL_CHANNEL_CAPACITY);
    std::thread::scope(|s| {
        for _ in 0..local_worker_count(std::thread::available_parallelism()) {
            s.spawn(|| run_worker(&jobs, &aborted, read_candidate));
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
        let result = slot_rx
            .into_iter()
            .try_fold(init, |acc, slot| settle(slot, acc, &mut step));
        if result.is_err() {
            aborted.store(true, Ordering::Relaxed);
        }
        result
    })
}

/// Only storable candidates need a worker; errors and unstorable paths settle in place.
fn dispatch(entry: Result<Candidate<PathBuf>, IngestError>, jobs: &SyncSender<Job>) -> Slot {
    match entry? {
        Candidate::Unstorable(key) => Ok(Candidate::Unstorable(key)),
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

/// Waits for one slot's reply and folds its candidate into `acc`.
fn settle<T>(
    slot: Slot,
    acc: T,
    step: &mut impl FnMut(T, Candidate<Option<Vec<u8>>>) -> Result<T, IngestError>,
) -> Result<T, IngestError> {
    match slot? {
        Candidate::Unstorable(key) => step(acc, Candidate::Unstorable(key)),
        Candidate::Valid(path, reply) => {
            match reply.recv().unwrap_or_else(|_| Err(worker_stopped()))? {
                ReadOutcome::NotRegular => Ok(acc),
                ReadOutcome::Skipped => step(acc, Candidate::Valid(path, None)),
                ReadOutcome::Bytes(bytes) => step(acc, Candidate::Valid(path, Some(bytes))),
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
fn read_candidate(entry_path: &Path) -> WorkerReply {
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

    let Ok(capacity) = usize::try_from(meta.len()) else {
        return Ok(ReadOutcome::Skipped);
    };
    if capacity > MAX_FILE_SIZE_USIZE {
        return Ok(ReadOutcome::Skipped);
    }
    Ok(read_bounded(entry_path, capacity)?.map_or(ReadOutcome::Skipped, ReadOutcome::Bytes))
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

/// Reads at most `MAX_FILE_SIZE + 1` bytes; the extra byte lets the selector detect overflow.
/// Returns `Ok(None)` when the file is unavailable at open or read (`is_unavailable_file`).
/// `capacity` is the initial buffer capacity hint from metadata.
fn read_bounded(path: &Path, capacity: usize) -> Result<Option<Vec<u8>>, IngestError> {
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(err) if is_unavailable_file(&err) => return Ok(None),
        Err(err) => return Err(io_error_at(path, &err)),
    };
    let mut buf = Vec::with_capacity(capacity);
    match file.take(MAX_FILE_SIZE + 1).read_to_end(&mut buf) {
        Ok(_) => Ok(Some(buf)),
        Err(err) if is_unavailable_file(&err) => Ok(None),
        Err(err) => Err(io_error_at(path, &err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::shell::testing::run_with_timeout;

    #[test]
    fn read_bounded_caps_and_reports_unavailable() -> Result<(), Box<dyn std::error::Error>> {
        let root = temp_dir("read_bounded")?;
        let exact = root.join("exact.txt");
        let over = root.join("over.txt");
        let kib = root.join("kib.txt");
        let missing = root.join("missing.txt");
        let kib_payload = vec![b'y'; 64 * 1024];
        fs::write(&exact, vec![b'x'; MAX_FILE_SIZE_USIZE])?;
        fs::write(&over, vec![b'x'; MAX_FILE_SIZE_USIZE + 1])?;
        fs::write(&kib, &kib_payload)?;

        let cases = [
            (
                &exact,
                MAX_FILE_SIZE_USIZE,
                Some(MAX_FILE_SIZE_USIZE),
                "exact limit",
            ),
            (
                &over,
                MAX_FILE_SIZE_USIZE + 1,
                Some(MAX_FILE_SIZE_USIZE + 1),
                "one byte over",
            ),
            (&kib, kib_payload.len(), Some(kib_payload.len()), "64 KiB"),
            (&missing, 0, None, "unlinked before open"),
        ];
        for (path, capacity, expected_len, label) in cases {
            let read = read_bounded(path, capacity)?;
            assert_eq!(read.as_ref().map(Vec::len), expected_len, "{label}");
        }
        assert_eq!(
            read_bounded(&kib, kib_payload.len())?.as_deref(),
            Some(kib_payload.as_slice())
        );
        Ok(())
    }

    #[test]
    fn read_candidate_classifies_unavailable_oversized_and_directory_entries()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = temp_dir("read_candidate_cases")?;
        let unlinked = root.join("a.txt");
        fs::write(&unlinked, "content")?;
        fs::remove_file(&unlinked)?;
        let large = root.join("large.txt");
        fs::write(&large, vec![b'x'; MAX_FILE_SIZE_USIZE + 1])?;
        let sub = root.join("subdir");
        fs::create_dir(&sub)?;

        assert!(matches!(read_candidate(&unlinked)?, ReadOutcome::Skipped));
        assert!(matches!(read_candidate(&large)?, ReadOutcome::Skipped));
        assert!(matches!(read_candidate(&sub)?, ReadOutcome::NotRegular));
        Ok(())
    }

    #[test]
    fn unavailable_errors_skip_others_fail() {
        // Windows delete-pending and lock-violation codes are unavailable; other errors are fatal.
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
        let root = temp_dir("read_candidate_fifo")?;
        let fifo = root.join("pipe");
        crate::shell::testing::make_fifo(&fifo)?;

        // Opening a FIFO with no writer blocks, so an `open` regression surfaces as a timeout.
        let is_not_regular = run_with_timeout(move || {
            read_candidate(&fifo).map(|obs| matches!(obs, ReadOutcome::NotRegular))
        });
        assert!(is_not_regular?, "a FIFO is not a candidate");
        Ok(())
    }

    use crate::shell::testing::temp_dir;
    use std::fs;

    #[test]
    fn candidates_arrive_in_path_order() -> Result<(), Box<dyn std::error::Error>> {
        let root = temp_dir("candidate_order")?;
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

        let arrived = fold_candidates(
            &root,
            None,
            &ExcludePatterns::default(),
            Vec::new(),
            |mut paths, candidate| {
                if let Candidate::Valid(path, _) = candidate {
                    paths.push(path.to_string());
                }
                Ok(paths)
            },
        )?;

        let mut expected = arrived.clone();
        expected.sort_by(|a, b| a.split('/').cmp(b.split('/')));
        assert_eq!(arrived.len(), 52);
        assert_eq!(arrived, expected);
        Ok(())
    }

    #[test]
    fn earlier_candidate_error_wins_over_later_walk_error() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = temp_dir("ordered_candidate_error")?;
        fs::write(root.join("a.txt"), "first")?;
        fs::create_dir(root.join("z"))?;
        fs::write(root.join("z/.gitignore"), b"\xff")?;

        let fold = |fail_first| {
            fold_candidates(&root, None, &ExcludePatterns::default(), (), |(), _| {
                if fail_first {
                    Err(IngestError::Io(io::Error::other("first candidate")))
                } else {
                    Ok(())
                }
            })
        };
        assert!(
            matches!(fold(false), Err(IngestError::Io(err)) if err.kind() == io::ErrorKind::InvalidData)
        );
        assert!(
            matches!(fold(true), Err(IngestError::Io(err)) if err.to_string() == "first candidate")
        );
        Ok(())
    }

    #[test]
    fn early_abort_disconnects_and_joins_when_queue_overflows()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = temp_dir("early_abort")?;
        for file_index in 0..(LOCAL_CHANNEL_CAPACITY + 10) {
            fs::write(root.join(format!("file_{file_index:03}.txt")), "content")?;
        }

        let err = fold_candidates(
            &root,
            None,
            &ExcludePatterns::default(),
            0,
            |_acc, _candidate| {
                Err(IngestError::Io(io::Error::other(
                    "abort on first candidate",
                )))
            },
        );
        assert!(err.is_err());
        Ok(())
    }

    #[test]
    fn worker_releases_receiver_before_reading() {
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
    }

    #[test]
    fn worker_drains_queued_jobs_without_reading_or_replying_when_aborted() {
        let (job_tx, job_rx) = sync_channel(1);
        let jobs = Mutex::new(job_rx);
        let (reply, pending) = sync_channel(1);
        let entry_path = PathBuf::from("test.txt");
        assert!(job_tx.send(Job { entry_path, reply }).is_ok());
        drop(job_tx);
        run_worker(&jobs, &AtomicBool::new(true), |_| {
            panic!("must not read after abort");
        });
        assert!(pending.recv().is_err());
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

        // 1. dispatch when walk entry is Err
        let walk_err = IngestError::Io(io::Error::other("walk failed"));
        let slot = dispatch(Err(walk_err), &job_tx);
        assert!(slot.is_err());

        let res = settle(slot, 0, &mut |_acc, _c| Ok(1));
        assert!(res.is_err());

        // 2. dispatch when job_tx is disconnected
        let candidate = Candidate::Valid("test.txt".into(), PathBuf::from("test.txt"));
        let slot = dispatch(Ok(candidate), &job_tx);
        // jobs.send fails, returning Err(worker_stopped())
        assert!(slot.is_err());
        let res = settle(slot, 0, &mut |_acc, _c| Ok(1));
        assert!(res.is_err());

        // 3. settle with Valid candidate where reply sender is dropped
        let (reply_tx, reply_rx) = sync_channel(1);
        drop(reply_tx);
        let res = settle(
            Ok(Candidate::Valid("test.txt".into(), reply_rx)),
            0,
            &mut |_acc, _c| Ok(1),
        );
        assert!(res.is_err());

        // 4. settle with Valid candidate where outcome is NotRegular
        let (reply_tx, reply_rx) = sync_channel(1);
        reply_tx.send(Ok(ReadOutcome::NotRegular)).unwrap();
        let res = settle(
            Ok(Candidate::Valid("test.txt".into(), reply_rx)),
            42,
            &mut |_acc, _c| Ok(1),
        )
        .unwrap();
        assert_eq!(res, 42);

        // 5. settle with Valid candidate where outcome is Skipped, and Unstorable candidate
        let (reply_tx, reply_rx) = sync_channel(1);
        reply_tx.send(Ok(ReadOutcome::Skipped)).unwrap();
        let res = settle(
            Ok(Candidate::Valid("test.txt".into(), reply_rx)),
            42,
            &mut |acc, _c| Ok(acc + 1),
        )
        .unwrap();
        assert_eq!(res, 43);

        let unstorable = dispatch(
            Ok(Candidate::Unstorable(b"\xff".as_slice().into())),
            &job_tx,
        );
        assert!(matches!(unstorable, Ok(Candidate::Unstorable(_))));
        let res = settle(unstorable, 43, &mut |acc, _c| Ok(acc + 1)).unwrap();
        assert_eq!(res, 44);
    }
}
