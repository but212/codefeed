//! Byte-budget metering for streaming tar archives: per-read caps and overrun latching.
//!
//! The shell's [`crate::shell::remote::archive`] drives entry admission; this module owns the
//! `I-05` stream budget (`StreamMeter`, `Metered`, `drain_entry`) on top of the pure
//! [`MeterState`] state machine in `src/core/remote/archive.rs`.

use std::cell::Cell;
use std::io::{self, Read};

use tar::{Entry, EntryType};

use crate::core::error::ErrorDetail;
use crate::core::remote::archive::{MeterState, Overrun};
use crate::shell::error::IngestError;

/// Byte meters on the decompressed stream. The header budget (I-05) is scoped to each `Entries::next`
/// call via [`StreamMeter::with_header_budget`], so only the reads tar makes for headers and
/// extension bodies count against it. The total counts physical reads and reconstructed sparse holes.
pub(super) struct StreamMeter {
    state: Cell<MeterState>,
}

impl StreamMeter {
    /// Creates an unmetered stream meter.
    #[must_use]
    pub(super) const fn new() -> Self {
        Self {
            state: Cell::new(MeterState::new()),
        }
    }

    /// Arms `MAX_ARCHIVE_HEADER_BYTES` for the duration of `f` and disarms it on exit, even on panic.
    pub(super) fn with_header_budget<T>(&self, f: impl FnOnce() -> T) -> T {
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
    pub(super) fn total(&self) -> Result<u64, IngestError> {
        self.state
            .get()
            .total()
            .map_err(|overrun| overrun.into_domain_error().into())
    }

    /// Maps a failure while streaming the archive to a run error. A limit overrun is a policy violation
    /// (for a header, the entry's path is never parsed, so it cannot be counted as skipped). Any other
    /// `io::Error` here comes from the network body, gzip, or tar decoding, so it never surfaces as a
    /// filesystem error.
    pub(super) fn stream_error(&self, err: &io::Error) -> IngestError {
        self.state.get().overrun().map_or_else(
            || IngestError::Http(ErrorDetail::new(err.to_string())),
            |overrun| overrun.into_domain_error().into(),
        )
    }

    /// Largest read allowed now, applying the armed header budget and the stream total.
    pub(super) fn read_limit(&self, requested: usize) -> Result<usize, Overrun> {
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
        result.map_err(|overrun| overrun.into_domain_error().into())
    }
}

/// Reader that applies a [`StreamMeter`] to the decompressed stream.
pub(super) struct Metered<'a, R> {
    inner: R,
    meter: &'a StreamMeter,
}

impl<'a, R> Metered<'a, R> {
    /// Wraps `inner` so every read is capped and charged against `meter`.
    #[must_use]
    pub(super) const fn new(inner: R, meter: &'a StreamMeter) -> Self {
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
pub(super) fn drain_entry<R: Read>(
    entry: &mut Entry<R>,
    meter: &StreamMeter,
) -> Result<(), IngestError> {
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
            .record(drained - physical)
            .map_err(|overrun| IngestError::from(overrun.into_domain_error()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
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
