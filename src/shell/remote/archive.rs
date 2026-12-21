//! Tarball archive streaming ingestion, entry admission, and the `I-05` stream budget.

use std::cell::Cell;
use std::io::{self, BufReader, Read};

use flate2::bufread::MultiGzDecoder;
use tar::{Archive, Entry, EntryType};

use crate::core::path::{Candidate, Subpath};
use crate::core::policy::{ExcludePatterns, Limits};
use crate::core::remote::archive::{
    ARCHIVE_PAX_GLOBAL_BYTES, MeterState, Overrun, ScopedEntryKind, TarEntry,
    classify_regular_entry, classify_scoped_entry, parse_pax_comment,
};
use crate::core::selector::{Collection, Selector};
use crate::shell::error::IngestError;
use crate::shell::io::read_capped;

/// Capacity in bytes for buffering incoming archive decompression streams.
const ARCHIVE_BUFFER_BYTES: usize = 64 * 1024;

/// Byte meters on the decompressed stream. The header budget (I-05) is scoped to each `Entries::next`
/// call via [`StreamMeter::with_header_budget`], so only the reads tar makes for headers and
/// extension bodies count against it. The total counts physical reads and reconstructed sparse holes.
struct StreamMeter {
    state: Cell<MeterState>,
}

impl StreamMeter {
    /// Creates an unmetered stream meter.
    #[must_use]
    const fn new() -> Self {
        Self {
            state: Cell::new(MeterState::new()),
        }
    }

    /// Arms `MAX_ARCHIVE_HEADER_BYTES` for the duration of `f` and disarms it on exit, even on panic.
    fn with_header_budget<T>(&self, f: impl FnOnce() -> T) -> T {
        struct Disarm<'a>(&'a StreamMeter);
        impl Drop for Disarm<'_> {
            fn drop(&mut self) {
                self.0.state.set(self.0.state.get().disarm_header());
            }
        }
        self.state.set(self.state.get().arm_header());
        let _disarm = Disarm(self);
        f()
    }

    /// Decompressed bytes and reconstructed sparse holes charged so far.
    fn total(&self) -> Result<u64, IngestError> {
        self.state
            .get()
            .total()
            .map_err(|overrun| IngestError::Domain(overrun.into_domain_error()))
    }

    /// Maps a failure while streaming the archive to a run error. A limit overrun is a policy violation
    /// (for a header, the entry's path is never parsed, so it cannot be counted as skipped). Any other
    /// `io::Error` here comes from the network body, gzip, or tar decoding, so it never surfaces as a
    /// filesystem error.
    fn stream_error(&self, err: &io::Error) -> IngestError {
        self.state.get().overrun().map_or_else(
            || IngestError::http(err.to_string()),
            |overrun| IngestError::Domain(overrun.into_domain_error()),
        )
    }

    /// Largest read allowed now, applying the armed header budget and the stream total.
    fn read_limit(&self, requested: usize) -> Result<usize, Overrun> {
        let (next, result) = self.state.get().read_limit(requested);
        self.state.set(next);
        result
    }

    /// Accounts for physical bytes read or sparse holes reconstructed.
    fn record(&self, read: u64) -> Result<(), Overrun> {
        let (next, result) = self.state.get().record(read);
        self.state.set(next);
        result
    }

    /// Checks whether a sparse entry of logical `size` fits within remaining decompressed budget.
    fn check_sparse(&self, size: u64) -> Result<(), IngestError> {
        let (next, result) = self.state.get().check_sparse(size);
        self.state.set(next);
        result.map_err(|overrun| IngestError::Domain(overrun.into_domain_error()))
    }
}

/// Reader that applies a [`StreamMeter`] to the decompressed stream.
struct Metered<'a, R> {
    inner: R,
    meter: &'a StreamMeter,
}

impl<'a, R> Metered<'a, R> {
    /// Wraps `inner` so every read is capped and charged against `meter`.
    #[must_use]
    const fn new(inner: R, meter: &'a StreamMeter) -> Self {
        Self { inner, meter }
    }
}

impl<R: Read> Read for Metered<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let cap = self
            .meter
            .read_limit(buf.len())
            .map_err(|overrun| io::Error::other(overrun.message()))?;
        let read = self.inner.read(&mut buf[..cap])?;
        self.meter
            .record(read as u64)
            .map_err(|overrun| io::Error::other(overrun.message()))?;
        Ok(read)
    }
}

/// Discards the unread body. Sparse holes count toward the stream budget even though tar generates
/// them without reading the underlying stream. Sparse entries are never read before this call.
fn drain_entry<R: Read>(entry: &mut Entry<R>, meter: &StreamMeter) -> Result<(), IngestError> {
    let sparse = entry.header().entry_type() == EntryType::GNUSparse;
    let before = meter.total()?;
    if sparse {
        meter.check_sparse(entry.size())?;
    }
    let drained =
        io::copy(entry, &mut io::sink()).map_err(|err: io::Error| meter.stream_error(&err))?;
    if sparse {
        // Physical data was already charged by Metered; charge only the synthesized holes.
        let physical = meter.total()? - before;
        meter
            .record(drained.saturating_sub(physical))
            .map_err(Overrun::into_domain_error)?;
    }
    Ok(())
}

/// Collects files from a tarball reader into a [`Collection`].
///
/// Streams entries via [`ARCHIVE_BUFFER_BYTES`], reads PAX global commit revisions (falling back to
/// `default_reference`), filters entries via core policies (and optional `subpath` scoping), and
/// feeds candidates to [`Selector`].
pub(super) fn collect<R: Read>(
    reader: R,
    label: impl Into<String>,
    default_reference: Option<&str>,
    subpath: Option<&Subpath>,
    exclude: &ExcludePatterns,
    limits: Limits,
) -> Result<Collection, IngestError> {
    let meter = StreamMeter::new();
    let mut archive = Archive::new(Metered::new(
        MultiGzDecoder::new(BufReader::with_capacity(ARCHIVE_BUFFER_BYTES, reader)),
        &meter,
    ));
    let mut entries = archive
        .entries()
        .map_err(|err: io::Error| meter.stream_error(&err))?;
    let mut parsed_revision = None;
    let mut selector = Selector::with_limits(limits);
    let mut saw_subpath = false;
    let mut content_scratch = Vec::with_capacity(32 * 1024);

    while let Some(entry_res) = meter.with_header_budget(|| entries.next()) {
        let mut entry = entry_res.map_err(|err: io::Error| meter.stream_error(&err))?;
        content_scratch.clear();
        match entry.header().entry_type() {
            EntryType::XGlobalHeader => {
                (&mut entry)
                    .take(ARCHIVE_PAX_GLOBAL_BYTES)
                    .read_to_end(&mut content_scratch)
                    .map_err(|err| meter.stream_error(&err))?;
                parsed_revision = parsed_revision.or_else(|| parse_pax_comment(&content_scratch));
            }
            entry_type => {
                // Skip non-regular entries (and directories/symlinks without `--path`) before path decoding.
                let outcome = match (entry_type, subpath) {
                    (EntryType::Regular | EntryType::Continuous, None) => {
                        match classify_regular_entry(
                            &entry.path_bytes(),
                            exclude,
                            limits.max_path_depth,
                        )? {
                            Some(candidate) => TarEntry::Candidate(candidate),
                            None => TarEntry::Outside,
                        }
                    }
                    (EntryType::Regular | EntryType::Continuous, Some(subpath)) => {
                        classify_scoped_entry(
                            &entry.path_bytes(),
                            ScopedEntryKind::Regular,
                            subpath,
                            exclude,
                            limits.max_path_depth,
                        )?
                    }
                    (EntryType::Directory, Some(subpath)) => classify_scoped_entry(
                        &entry.path_bytes(),
                        ScopedEntryKind::Directory,
                        subpath,
                        exclude,
                        limits.max_path_depth,
                    )?,
                    (EntryType::Symlink, Some(subpath)) => classify_scoped_entry(
                        &entry.path_bytes(),
                        ScopedEntryKind::Symlink,
                        subpath,
                        exclude,
                        limits.max_path_depth,
                    )?,
                    _ => TarEntry::Outside,
                };
                match outcome {
                    TarEntry::Candidate(Candidate::Unstorable) => {
                        saw_subpath = true;
                        selector = selector.admit_unstorable();
                    }
                    TarEntry::Candidate(Candidate::Valid(path)) => {
                        saw_subpath = true;
                        let pending = selector.admit(path)?;
                        let bytes = if entry.size() > limits.max_file_size {
                            None
                        } else {
                            read_capped(&mut entry, limits.max_file_size, &mut content_scratch)
                                .map_err(|err| meter.stream_error(&err))?;
                            Some(content_scratch.as_slice())
                        };
                        selector = pending.observe(bytes)?;
                    }
                    TarEntry::SubpathPresent => {
                        saw_subpath = true;
                    }
                    TarEntry::Outside => {}
                }
            }
        }
        drain_entry(&mut entry, &meter)?;
    }
    // Tar stops at its end marker, before gzip necessarily checks every member's checksum and size.
    // Keep all remaining members inside the stream budget while validating their trailers.
    io::copy(&mut archive.into_inner(), &mut io::sink()).map_err(|err| meter.stream_error(&err))?;

    if subpath.is_some() && !saw_subpath {
        return Err(IngestError::invalid_source(
            "subpath not found in repository",
        ));
    }

    let revision = parsed_revision.or_else(|| default_reference.map(str::to_string));
    Ok(selector.finish(label.into(), revision, subpath.cloned())?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::error::DomainError;

    use crate::core::policy::{
        MAX_ARCHIVE_BYTES, MAX_ARCHIVE_HEADER_BYTES, MAX_FILE_SIZE, MAX_FILE_SIZE_USIZE,
    };
    use crate::shell::testing::{gzip_archive, gzip_tarball};

    fn gnu_header(kind: EntryType, name: &[u8], size: u64, mode: u32) -> tar::Header {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(size);
        header.set_mode(mode);
        header.as_mut_bytes()[..name.len()].copy_from_slice(name);
        header.set_cksum();
        header
    }

    fn collect_default(
        reader: impl Read,
        label: &str,
        default_reference: Option<&str>,
    ) -> Result<Collection, IngestError> {
        collect(
            reader,
            label,
            default_reference,
            None,
            &ExcludePatterns::default(),
            Limits::default(),
        )
    }

    #[test]
    fn collects_files_and_extracts_pax_sha() {
        let pax_comment = b"52 comment=c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950\n";
        let mock_data = gzip_tarball(&[
            ("pax_global_header", pax_comment, EntryType::XGlobalHeader),
            ("repo-root/", b"", EntryType::Directory),
            (
                "repo-root/Cargo.toml",
                b"[package]\nname = \"test\"",
                EntryType::Regular,
            ),
            ("repo-root/src/main.rs", b"fn main() {}", EntryType::Regular),
            ("repo-root/Cargo.lock", b"lockfile", EntryType::Regular),
            ("repo-root/poetry.lock", b"lockfile", EntryType::Regular),
            ("repo-root/id_ecdsa", b"PRIVATE KEY", EntryType::Regular),
            (
                "repo-root/image.png",
                b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
                EntryType::Regular,
            ),
        ]);

        let result = collect_default(
            mock_data.as_slice(),
            "https://github.com/but212/codefeed",
            None,
        )
        .expect("collection should succeed");

        assert_eq!(
            result.revision(),
            Some("c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950")
        );
        assert_eq!(result.label(), "https://github.com/but212/codefeed");

        let paths: Vec<&str> = result.iter().map(|f| f.path).collect();
        assert_eq!(paths, vec!["Cargo.toml", "src/main.rs"]);

        // Cargo.lock is ignored (neither candidate nor skipped)
        // image.png is binary (contains NUL byte -> skipped = 1)
        assert_eq!(result.skipped(), 1);

        let named_pax = gzip_tarball(&[(
            "repo-root/pax_global_header",
            b"hello content",
            EntryType::Regular,
        )]);
        let named_result =
            collect_default(named_pax.as_slice(), "https://github.com/owner/repo", None)
                .expect("collection should succeed");
        assert_eq!(named_result.len(), 1);
        let first = named_result.iter().next().unwrap();
        assert_eq!(first.path, "pax_global_header");
        assert_eq!(first.content, "hello content");
        assert_eq!(named_result.revision(), None);

        let hidden_non_utf8 = gzip_archive(|tar| {
            let header = gnu_header(EntryType::Regular, b"repo-root/.git/\xff", 5, 0o644);
            tar.append(&header, &b"dummy"[..]).unwrap();
        });
        let hidden_result = collect_default(
            hidden_non_utf8.as_slice(),
            "https://github.com/owner/repo",
            None,
        )
        .expect("collection should succeed");
        assert_eq!(hidden_result.len(), 0);
        assert_eq!(
            hidden_result.skipped(),
            0,
            "hidden entries must never be accounted as candidates or skipped"
        );

        let trailing_pax = gzip_tarball(&[
            ("repo-root/file.txt", b"content", EntryType::Regular),
            ("pax_global_header", pax_comment, EntryType::XGlobalHeader),
        ]);
        let trailing_result = collect_default(
            trailing_pax.as_slice(),
            "https://github.com/owner/repo",
            None,
        )
        .expect("collection should succeed");
        assert_eq!(
            trailing_result.revision(),
            Some("c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950")
        );
        assert_eq!(trailing_result.len(), 1);
    }

    #[test]
    fn skips_too_large_files_and_reads_exact_limit_in_full() {
        let mock_data = gzip_tarball(&[
            (
                "repo-root/exact.txt",
                &vec![b'x'; MAX_FILE_SIZE_USIZE],
                EntryType::Regular,
            ),
            (
                "repo-root/large.txt",
                &vec![b'x'; MAX_FILE_SIZE_USIZE + 10],
                EntryType::Regular,
            ),
        ]);

        let result = collect_default(
            mock_data.as_slice(),
            "https://github.com/owner/repo",
            Some("main"),
        )
        .expect("collection should succeed");

        let files: Vec<_> = result.iter().collect();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "exact.txt");
        assert_eq!(files[0].content.len(), MAX_FILE_SIZE_USIZE);
        assert_eq!(result.skipped(), 1);

        let pax_over = gzip_archive(|tar| {
            let mut pax_header = tar::Header::new_gnu();
            pax_header.set_entry_type(EntryType::XHeader);
            let pax_data = format!("16 size={}\n", MAX_FILE_SIZE + 10);
            pax_header.set_size(pax_data.len() as u64);
            pax_header.set_mode(0o644);
            pax_header.set_cksum();
            tar.append_data(
                &mut pax_header,
                "repo-root/PaxHeaders/pax_large.txt",
                pax_data.as_bytes(),
            )
            .unwrap();

            let file_header = gnu_header(EntryType::Regular, b"repo-root/pax_large.txt", 0, 0o644);
            let large_payload = vec![b'a'; MAX_FILE_SIZE_USIZE + 10];
            tar.append(&file_header, large_payload.as_slice()).unwrap();
        });

        let pax_result = collect_default(
            pax_over.as_slice(),
            "https://github.com/owner/repo",
            Some("main"),
        )
        .expect("collection should succeed");

        assert_eq!(pax_result.len(), 0);
        assert_eq!(pax_result.skipped(), 1);
    }

    fn append_regular<W: io::Write>(
        tar: &mut tar::Builder<W>,
        path: impl AsRef<std::path::Path>,
        body: &[u8],
    ) {
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, path, body).unwrap();
    }

    #[test]
    fn unstorable_paths_forward_to_selector() {
        let raw_paths = |paths: &[&[u8]]| {
            gzip_archive(|tar| {
                for &path in paths {
                    let mut long = tar::Header::new_gnu();
                    long.set_entry_type(EntryType::GNULongName);
                    long.set_size(path.len() as u64 + 1);
                    long.set_cksum();
                    tar.append(&long, path.chain(io::repeat(0).take(1)))
                        .unwrap();

                    append_regular(tar, "repo-root/placeholder", b"x");
                }
            })
        };
        let distinct = raw_paths(&[b"repo/src/\xff/a", b"repo/src/\xff/b"]);
        let result = collect_default(distinct.as_slice(), "test", None).unwrap();
        assert_eq!(result.len(), 0);
        assert_eq!(result.skipped(), 2);

        // Unstorable paths are counted as skipped without participating in duplicate path checks.
        let duplicate = raw_paths(&[b"r1/src/\xff/file", b"r2//src/./\xff/file"]);
        let result = collect_default(duplicate.as_slice(), "test", None).unwrap();
        assert_eq!(result.len(), 0);
        assert_eq!(result.skipped(), 2);
    }

    #[test]
    fn non_regular_entries_are_dropped_before_path_normalization() {
        // Pins the documented order: entry type filtering runs before tar path decoding and
        // normalization, so non-regular entries with non-UTF-8 or traversal paths are ignored.
        let mock_data = gzip_archive(|tar| {
            for (kind, mode, name) in [
                (EntryType::Symlink, 0o777, &b"repo-root/\xff_symlink"[..]),
                (EntryType::Directory, 0o755, &b"repo-root/\xff_dir/"[..]),
                (EntryType::Directory, 0o755, &b"repo-root/../x/"[..]),
                (EntryType::Symlink, 0o777, &b"repo-root/../y"[..]),
            ] {
                let header = gnu_header(kind, name, 0, mode);
                tar.append(&header, &b""[..]).unwrap();
            }
        });

        let result = collect_default(mock_data.as_slice(), "https://github.com/owner/repo", None)
            .expect("collection should succeed");

        assert_eq!(result.len(), 0);
        assert_eq!(result.skipped(), 0);
    }

    #[test]
    fn sparse_entries_preserve_following_files_or_fail_before_expansion() {
        for hole in [0, MAX_FILE_SIZE, MAX_ARCHIVE_BYTES, 1_u64 << 60] {
            let mut header = tar::Header::new_gnu();
            header.set_path("repo-root/sparse").unwrap();
            header.set_entry_type(EntryType::GNUSparse);
            header.set_size(1);
            let gnu = header.as_gnu_mut().unwrap();
            gnu.set_real_size(hole + 1);
            gnu.sparse[0].set_offset(hole);
            gnu.sparse[0].set_length(1);
            header.set_cksum();
            let mut raw = header.as_bytes().to_vec();
            raw.push(b'x');
            raw.resize(1024, 0); // Keep the sparse header, physical body, and its padding.
            let mut tail = tar::Builder::new(Vec::new());
            append_regular(&mut tail, "repo-root/keep.txt", b"ok");
            raw.extend(tail.into_inner().unwrap());
            let gzip = flate2::read::GzEncoder::new(raw.as_slice(), flate2::Compression::fast());
            let result = collect_default(gzip, "test", None);
            if hole < MAX_ARCHIVE_BYTES {
                let collection = result.unwrap();
                assert_eq!(collection.skipped(), 0);
                let files: Vec<_> = collection.iter().collect();
                assert_eq!(files.len(), 1);
                assert_eq!((files[0].path, files[0].content), ("keep.txt", "ok"));
            } else {
                assert!(matches!(
                    result,
                    Err(IngestError::Domain(DomainError::InvalidMetadata(_)))
                ));
            }
        }
    }

    fn gzip_members(parts: &[&[u8]]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for &part in parts {
            flate2::read::GzEncoder::new(part, flate2::Compression::fast())
                .read_to_end(&mut bytes)
                .unwrap();
        }
        bytes
    }

    #[test]
    fn archive_rejects_candidates_before_reading_their_bodies() {
        use crate::core::policy::MAX_FILE_COUNT;

        struct UnavailableBody;
        impl Read for UnavailableBody {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("body unavailable"))
            }
        }

        for (admitted, next) in [(1, 0), (MAX_FILE_COUNT, MAX_FILE_COUNT)] {
            let mut tar = tar::Builder::new(Vec::new());
            for i in 0..admitted {
                append_regular(&mut tar, format!("repo-root/{i}.txt"), &[]);
            }
            append_regular(&mut tar, format!("repo-root/{next}.txt"), b"x");
            let raw = tar.into_inner().unwrap();
            let headers = gzip_members(&[&raw[..(admitted + 1) * 512]]);
            let result = collect(
                headers.as_slice().chain(UnavailableBody),
                "fixture",
                None,
                None,
                &ExcludePatterns::default(),
                Limits::default(),
            );
            let err = result.unwrap_err();
            if admitted == MAX_FILE_COUNT {
                assert!(
                    matches!(
                        err,
                        IngestError::Domain(DomainError::CandidateLimitExceeded(_))
                    ),
                    "{err}"
                );
            } else {
                assert!(
                    matches!(err, IngestError::Domain(DomainError::InvalidMetadata(_))),
                    "{err}"
                );
            }
        }
    }

    #[test]
    fn concatenated_gzip_members_preserve_files() {
        let expected = [("a.txt", "hello"), ("b.txt", "world")];
        let mut tar = tar::Builder::new(Vec::new());
        for (name, content) in expected {
            append_regular(&mut tar, format!("repo-root/{name}"), content.as_bytes());
        }
        let raw = tar.into_inner().unwrap();
        // Cover boundaries between entries and within a header, body, padding, and end marker.
        for split in [1024, 0, 1, 513, 519, raw.len() - 1, raw.len()] {
            let bytes = gzip_members(&[&raw[..split], &raw[split..]]);
            let collection = collect_default(bytes.as_slice(), "label", None)
                .unwrap_or_else(|error| panic!("split {split}: {error}"));
            let files: Vec<_> = collection.iter().map(|f| (f.path, f.content)).collect();
            assert_eq!(files, expected, "split {split}");
            assert_eq!(collection.skipped(), 0);
        }
    }

    #[test]
    fn concatenated_gzip_members_share_the_decompressed_stream_budget() {
        let member = [b'a'; 1024];
        let stream = gzip_members(&[&member, &member]);
        let meter = StreamMeter::new();
        meter.with_header_budget(|| ());
        let mut reader = Metered::new(flate2::read::MultiGzDecoder::new(stream.as_slice()), &meter);
        let total = io::copy(&mut reader, &mut io::sink()).unwrap();
        assert_eq!(total, 2048);
        let over_header = usize::try_from(MAX_ARCHIVE_HEADER_BYTES).unwrap() + 1;
        assert_eq!(meter.total().unwrap(), 2048);
        assert_eq!(meter.read_limit(over_header), Ok(over_header));

        // Each member fits alone; only the combined decoded size can exceed the stream budget.
        let half = MAX_ARCHIVE_BYTES / 2;
        let first =
            flate2::read::GzEncoder::new(io::repeat(0).take(half), flate2::Compression::fast());
        let later = flate2::read::GzEncoder::new(
            io::repeat(0).take(MAX_ARCHIVE_BYTES - half + 1),
            flate2::Compression::fast(),
        );
        let result = collect_default(first.chain(later), "label", None);
        assert!(
            matches!(
                &result,
                Err(IngestError::Domain(DomainError::InvalidMetadata(message))) if message.contains("MAX_ARCHIVE_BYTES")
            ),
            "{result:?}"
        );
    }

    #[test]
    fn gzip_payload_and_trailer_corruption_fail_collection() {
        use std::io::Write;

        let mut tar = tar::Builder::new(Vec::new());
        append_regular(&mut tar, "repo-root/a.txt", b"hello");
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::none());
        encoder.write_all(&tar.into_inner().unwrap()).unwrap();
        let intact = encoder.finish().unwrap();
        let full =
            collect_default(intact.as_slice(), "label", None).expect("intact stream collects");
        assert_eq!(full.iter().next().unwrap().content, "hello");

        let payload = intact.windows(5).position(|w| w == b"hello").unwrap();
        let mut bad_payload = intact.clone();
        bad_payload[payload] = b'j';
        let mut bad_crc = intact.clone();
        bad_crc[intact.len() - 8] ^= 1;
        let mut bad_size = intact.clone();
        bad_size[intact.len() - 4] ^= 1;
        for (case, bytes) in [
            ("payload", bad_payload),
            ("checksum", bad_crc),
            ("size", bad_size),
        ] {
            let result = collect_default(bytes.as_slice(), "label", None);
            assert!(
                matches!(result, Err(IngestError::Http(_))),
                "{case}: {result:?}"
            );
        }
        for missing in 1..=8 {
            let result = collect_default(&intact[..intact.len() - missing], "label", None);
            assert!(
                matches!(result, Err(IngestError::Http(_))),
                "missing {missing} trailer bytes: {result:?}"
            );
        }

        let first = gzip_tarball(&[("repo-root/a.txt", b"hello", EntryType::Regular)]);
        let later_intact = gzip_members(&[b"bytes after the tar end marker"]);
        let mut later_bad_crc = later_intact.clone();
        later_bad_crc[later_intact.len() - 8] ^= 1;
        let mut later_bad_size = later_intact.clone();
        later_bad_size[later_intact.len() - 4] ^= 1;
        for (case, later) in [
            ("later_checksum", later_bad_crc),
            ("later_size", later_bad_size),
            (
                "later_truncated",
                later_intact[..later_intact.len() - 1].to_vec(),
            ),
        ] {
            let result = collect_default(first.as_slice().chain(later.as_slice()), "label", None);
            assert!(
                matches!(result, Err(IngestError::Http(_))),
                "{case}: {result:?}"
            );
        }

        let Err(err) = collect_default(&b"not gzip"[..], "x", None) else {
            panic!("expected error");
        };
        assert!(matches!(err, IngestError::Http(_)), "{err}");
        assert!(err.to_string().starts_with("remote request failed:"));
    }

    #[test]
    fn archive_enforces_path_byte_skip_and_depth_limit() {
        use crate::core::policy::MAX_PATH_DEPTH;

        // A 5 000-byte path needs a `L` header that fits the budget, so it is skipped rather than failed.
        let long_name = format!("repo-root/{}", "a".repeat(5_000));
        let mock_data = gzip_tarball(&[
            (long_name.as_str(), b"content", EntryType::Regular),
            ("repo-root/src/main.rs", b"fn main() {}", EntryType::Regular),
        ]);

        let result = collect_default(mock_data.as_slice(), "https://github.com/owner/repo", None)
            .expect("collection should succeed");

        let paths: Vec<&str> = result.iter().map(|f| f.path).collect();
        assert_eq!(paths, vec!["src/main.rs"]);
        assert_eq!(result.skipped(), 1);

        let deep_path = format!(
            "repo-root/{}/file.txt",
            vec!["d"; MAX_PATH_DEPTH + 1].join("/")
        );
        let deep_data = gzip_tarball(&[(deep_path.as_str(), b"content", EntryType::Regular)]);

        let err = collect_default(deep_data.as_slice(), "https://github.com/owner/repo", None)
            .unwrap_err();
        assert!(
            matches!(&err, IngestError::Domain(DomainError::InvalidMetadata(msg)) if msg.contains("maximum directory depth")),
            "expected depth failure, got: {err:?}"
        );
    }

    /// Yields `data`, then fails the way a dropped connection does.
    struct DroppedAfter<'a> {
        data: &'a [u8],
    }

    impl Read for DroppedAfter<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.data.is_empty() {
                return Err(io::Error::other("connection reset"));
            }
            let n = buf.len().min(self.data.len());
            buf[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }

    #[test]
    fn stream_cut_at_any_offset_never_yields_partial_output() {
        // A PAX global header body and a multi-block file body are both read by the loop, so every
        // read site sees the cut.
        let body: Vec<u8> = (0..2048u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13).to_le_bytes()[0])
            .collect();
        let mock_data = gzip_tarball(&[
            (
                "pax_global_header",
                b"52 comment=c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950\n",
                EntryType::XGlobalHeader,
            ),
            ("repo-root/src/main.rs", body.as_slice(), EntryType::Regular),
        ]);

        let _ = collect_default(mock_data.as_slice(), "https://github.com/owner/repo", None)
            .expect("intact stream collects");

        for cut in 0..mock_data.len() {
            let reader = DroppedAfter {
                data: &mock_data[..cut],
            };
            let result = collect_default(reader, "https://github.com/owner/repo", None);
            assert!(
                matches!(result, Err(IngestError::Http(_))),
                "cut at {cut}: {result:?}"
            );
        }
    }

    #[test]
    fn oversized_header_fails_the_run() {
        let long_name = format!("repo-root/{}", "a".repeat(70_000));
        let hidden_name = format!("repo-root/.cache/{}/f.txt", "a".repeat(70_000));

        let cases = [
            // tar reads the `L` extension body whole before the path reaches policy.
            gzip_tarball(&[(long_name.as_str(), b"content", EntryType::Regular)]),
            // The PAX `x` body is read whole by tar, so an oversized path record fails the run.
            gzip_archive(|tar| {
                tar.append_pax_extensions([("path", long_name.as_bytes())])
                    .unwrap();
                append_regular(tar, "repo-root/x.txt", b"content");
            }),
            // The budget runs before classification, so a hidden entry that policy would drop still fails.
            gzip_tarball(&[
                (hidden_name.as_str(), b"content", EntryType::Regular),
                ("repo-root/src/main.rs", b"fn main() {}", EntryType::Regular),
            ]),
        ];

        for mock_data in cases {
            let err = collect_default(mock_data.as_slice(), "https://github.com/owner/repo", None)
                .unwrap_err();
            assert!(
                matches!(&err, IngestError::Domain(DomainError::InvalidMetadata(msg)) if msg.contains("MAX_ARCHIVE_HEADER_BYTES")),
                "expected header budget failure, got: {err:?}"
            );
        }
    }

    #[test]
    fn decompressed_stream_enforces_limit_at_boundary() {
        let single_entry_stream = |extra: i64| {
            let body_len = MAX_ARCHIVE_BYTES
                .checked_add_signed(extra - 512)
                .expect("limit exceeds the header length");
            let mut header = tar::Header::new_gnu();
            header.set_path("repo-root/big.txt").unwrap();
            header.set_entry_type(EntryType::Regular);
            header.set_size(body_len);
            header.set_mode(0o644);
            header.set_cksum();
            let raw =
                io::Cursor::new(header.as_bytes().to_vec()).chain(io::repeat(b'x').take(body_len));
            flate2::read::GzEncoder::new(raw, flate2::Compression::fast())
        };
        // One oversized entry is skipped, but its body is still drained from the stream.
        let at_limit = single_entry_stream(0);
        let result = collect_default(at_limit, "label", None)
            .expect("a stream of exactly the limit is accepted");
        assert_eq!(result.len(), 0);
        assert_eq!(result.skipped(), 1);

        let beyond_limit = single_entry_stream(1);
        let err = collect_default(beyond_limit, "label", None).unwrap_err();
        assert!(
            matches!(&err, IngestError::Domain(DomainError::InvalidMetadata(msg)) if msg.contains("MAX_ARCHIVE_BYTES")),
            "expected decompressed limit failure, got: {err:?}"
        );

        for (length, accepted) in [
            (MAX_ARCHIVE_HEADER_BYTES + 1, true),
            (MAX_ARCHIVE_BYTES, true),
            (MAX_ARCHIVE_BYTES + 1, false),
        ] {
            // The first zero block ends tar; the remaining bytes still belong to gzip.
            let stream = flate2::read::GzEncoder::new(
                io::repeat(0).take(length),
                flate2::Compression::fast(),
            );
            let result = collect_default(stream, "label", None);
            if accepted {
                let collection =
                    result.expect("trailing bytes within the stream budget are accepted");
                assert_eq!(collection.len(), 0);
                assert_eq!(collection.skipped(), 0);
            } else {
                assert!(
                    matches!(
                        &result,
                        Err(IngestError::Domain(DomainError::InvalidMetadata(message))) if message.contains("MAX_ARCHIVE_BYTES")
                    ),
                    "length {length}: {result:?}"
                );
            }
        }
    }

    #[test]
    fn subpath_scoping_filters_and_detects_missing_or_empty() {
        let gz = gzip_tarball(&[
            ("repo-root/README.md", b"root", EntryType::Regular),
            (
                "repo-root/crates/core/src/lib.rs",
                b"pub fn ok() {}",
                EntryType::Regular,
            ),
            ("repo-root/crates/core/app.log", b"log", EntryType::Regular),
            (
                "repo-root/crates/core_ext/lib.rs",
                b"other",
                EntryType::Regular,
            ),
        ]);
        let collect_subpath = |archive: &[u8], subpath: &Subpath, exclude: &ExcludePatterns| {
            collect(
                archive,
                "https://github.com/owner/repo",
                None,
                Some(subpath),
                exclude,
                Limits::default(),
            )
        };
        let subpath = Subpath::new("crates/core").unwrap();
        let ex = ExcludePatterns::new(["*.log"]).unwrap();
        let ok = collect_subpath(gz.as_slice(), &subpath, &ex).expect("subpath exists");
        let paths: Vec<_> = ok.iter().map(|f| f.path).collect();
        assert_eq!(paths, ["src/lib.rs"]);

        // Directory exists (has entries) but all are excluded -> empty digest succeeds.
        let ex_all = ExcludePatterns::new(["*"]).unwrap();
        let empty = collect_subpath(gz.as_slice(), &subpath, &ex_all)
            .expect("filtered-empty subpath succeeds");
        assert_eq!(empty.len(), 0);

        // Missing subpath -> fails.
        let missing = Subpath::new("crates/missing").unwrap();
        let err =
            collect_subpath(gz.as_slice(), &missing, &ExcludePatterns::default()).unwrap_err();
        assert!(matches!(
            err,
            IngestError::Domain(DomainError::InvalidSource(_))
        ));

        // Regular file as subpath -> fails.
        let file_sp = Subpath::new("README.md").unwrap();
        let err =
            collect_subpath(gz.as_slice(), &file_sp, &ExcludePatterns::default()).unwrap_err();
        assert!(matches!(
            err,
            IngestError::Domain(DomainError::InvalidSource(_))
        ));

        // Symlink as subpath -> fails as not a directory.
        let symlink_gz =
            gzip_tarball(&[("repo-root/crates/link", b"../other", EntryType::Symlink)]);
        let link_sp = Subpath::new("crates/link").unwrap();
        let err = collect_subpath(symlink_gz.as_slice(), &link_sp, &ExcludePatterns::default())
            .unwrap_err();
        assert!(
            matches!(err, IngestError::Domain(DomainError::InvalidSource(_)))
                && err.to_string().contains("not a directory"),
            "unexpected error: {err}"
        );
    }
}

#[cfg(test)]
mod meter_tests {
    use super::*;

    use crate::core::error::DomainError;
    use crate::core::policy::MAX_ARCHIVE_HEADER_BYTES;

    #[test]
    fn stream_meter_maps_wrapped_overrun_to_invalid_metadata() {
        let meter = StreamMeter::new();
        let cap = meter.read_limit(usize::MAX).unwrap();
        assert_eq!(meter.record(cap as u64), Err(Overrun::Decompressed));
        assert!(matches!(
            meter.stream_error(&io::Error::other("wrapped")),
            IngestError::Domain(DomainError::InvalidMetadata(_))
        ));
    }

    #[test]
    fn header_budget_disarms_on_panic() {
        let meter = StreamMeter::new();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            meter.with_header_budget(|| panic!("boom"));
        }));
        // The Drop guard must disarm on unwind too, so later reads are unmetered by the header.
        let over_header = usize::try_from(MAX_ARCHIVE_HEADER_BYTES).unwrap() + 1;
        assert_eq!(meter.total().unwrap(), 0);
        assert_eq!(meter.read_limit(over_header), Ok(over_header));
    }
}
