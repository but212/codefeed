//! Imperative shell ingestion error combining pure domain rejections and I/O or network failures.

use std::fmt::{self, Display, Formatter};
use std::io;
use std::path::Path;

use crate::core::error::{DomainError, ErrorDetail, sanitize_single_line};
use crate::core::remote::RemoteApiError;

/// Sanitized filesystem or OS I/O failure carried by [`IngestError::Io`].
///
/// Can only be constructed inside `crate::shell::error`, guaranteeing single-line,
/// control-character-free diagnostics (I-04) without re-sanitizing on display.
#[derive(Debug)]
pub struct IoError(io::Error);

impl IoError {
    /// Returns the underlying [`io::ErrorKind`].
    #[must_use]
    pub fn kind(&self) -> io::ErrorKind {
        self.0.kind()
    }
}

impl Display for IoError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for IoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

/// Top-level ingestion failure returned by the shell pipeline.
///
/// Separates pure [`DomainError`] rejections from imperative effect failures (`Io`, `Http`,
/// `Archive`, `Api`). All text payloads are sanitized by constructors (I-04), so embedded
/// user/remote text is single-line and control-character-free.
#[derive(Debug)]
#[non_exhaustive]
pub enum IngestError {
    /// Pure domain rule rejection from `crate::core`.
    Domain(DomainError),
    /// Local filesystem or process I/O failure.
    Io(IoError),
    /// Network transport or HTTP protocol failure contacting a remote repository host.
    Http(ErrorDetail),
    /// Archive decompression or tar decoding failure.
    Archive(ErrorDetail),
    /// Remote repository API returned a non-success HTTP status.
    Api(Box<RemoteApiError>),
}

// Keeps `Result<_, IngestError>` and local pipeline channel slots compact (see CHANGELOG [0.11.0]).
const _: () = assert!(size_of::<IngestError>() <= 40);

impl From<DomainError> for IngestError {
    fn from(error: DomainError) -> Self {
        Self::Domain(error)
    }
}

impl IngestError {
    /// Constructs a [`Domain`](Self::Domain) [`DomainError::InvalidSource`] error.
    #[cold]
    pub(crate) fn invalid_source(message: impl Into<String>) -> Self {
        Self::Domain(DomainError::invalid_source(message))
    }

    /// Constructs a [`Domain`](Self::Domain) [`DomainError::InvalidMetadata`] error.
    #[cold]
    pub(crate) fn invalid_metadata(message: impl Into<String>) -> Self {
        Self::Domain(DomainError::invalid_metadata(message))
    }

    /// Constructs an [`Http`](Self::Http) error. The message is sanitized because it may echo a remote payload.
    #[cold]
    pub(crate) fn http(message: impl Into<String>) -> Self {
        Self::Http(ErrorDetail::new(message))
    }

    /// Constructs an [`Archive`](Self::Archive) error for gzip/tar decoding failures.
    #[cold]
    pub(crate) fn archive(message: impl Into<String>) -> Self {
        Self::Archive(ErrorDetail::new(message))
    }

    /// Creates an [`IngestError::Io`] with message sanitized of control characters.
    #[cold]
    pub(crate) fn sanitized_io(kind: io::ErrorKind, message: String) -> Self {
        Self::Io(IoError(io::Error::new(kind, sanitize_single_line(message))))
    }

    /// I/O failure on `path`. Keeps the error kind and names the path, which a bare `io::Error` drops.
    #[cold]
    pub(crate) fn io_at(path: &Path, err: &io::Error) -> Self {
        Self::sanitized_io(err.kind(), format!("{}: {err}", path.display()))
    }
}

impl Display for IngestError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Domain(error) => write!(f, "{error}"),
            Self::Io(error) => write!(f, "filesystem error: {error}"),
            Self::Http(message) => write!(f, "remote request failed: {message}"),
            Self::Archive(message) => write!(f, "invalid archive: {message}"),
            Self::Api(error) => write!(f, "remote API error: {error}"),
        }
    }
}

impl std::error::Error for IngestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Domain(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::Api(error) => Some(error),
            Self::Http(_) | Self::Archive(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::remote::api_error;
    use std::error::Error as _;

    #[test]
    fn display_matches_each_variant() {
        let wrapped = IngestError::Domain(DomainError::usage("bad flag"));
        assert!(
            matches!(&wrapped, IngestError::Domain(DomainError::Usage(message)) if message == "bad flag"),
            "{wrapped:?}"
        );
        let cases: [(IngestError, String); 5] = [
            (
                IngestError::Api(Box::new(api_error(
                    &["GITHUB_TOKEN", "GH_TOKEN"],
                    500,
                    b"boom",
                    None,
                    false,
                ))),
                "remote API error: HTTP 500: boom".into(),
            ),
            (wrapped, "bad flag".into()),
            (
                IngestError::sanitized_io(io::ErrorKind::Other, "disk".into()),
                "filesystem error: disk".into(),
            ),
            (
                IngestError::http("timeout"),
                "remote request failed: timeout".into(),
            ),
            (
                IngestError::archive("corrupt gzip"),
                "invalid archive: corrupt gzip".into(),
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.to_string(), expected);
        }

        let path = Path::new("test\x1b[31m\nfile\x07.rs");
        let io_err = io::Error::new(io::ErrorKind::NotFound, "not found");
        let err = IngestError::io_at(path, &io_err);
        let msg = err.to_string();
        assert!(!msg.contains('\x1b'));
        assert!(!msg.contains('\n'));
        assert!(!msg.contains('\x07'));
        assert!(msg.contains("test\u{FFFD}[31m file\u{FFFD}.rs: not found"));
        assert!(err.source().is_some());

        let sanitized_io =
            IngestError::sanitized_io(io::ErrorKind::Other, "line1\n\x1b[31mline2".into());
        assert_eq!(
            sanitized_io.to_string(),
            "filesystem error: line1 \u{FFFD}[31mline2"
        );
        assert!(sanitized_io.source().is_some());
        assert!(IngestError::http("timeout").source().is_none());
        assert!(IngestError::archive("bad crc").source().is_none());
    }
}
