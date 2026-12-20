//! Imperative shell ingestion error combining pure domain rejections and I/O or network failures.

use std::fmt::{self, Display, Formatter};
use std::io;
use std::path::Path;

use crate::core::error::{DomainError, ErrorDetail, sanitize_single_line};
use crate::core::remote::RemoteApiError;

/// Top-level ingestion failure returned by the shell pipeline.
///
/// Separates pure [`DomainError`] rejections from imperative effect failures (`Io`, `Http`,
/// `Api`). All text payloads are sanitized by constructors (I-04), so embedded user/remote text is
/// single-line and control-character-free.
#[derive(Debug)]
#[non_exhaustive]
pub enum IngestError {
    /// Pure domain rule rejection from `crate::core`.
    Domain(DomainError),
    /// Local filesystem I/O failure.
    Io(io::Error),
    /// Network transport or connection failure contacting a remote repository host.
    Http(ErrorDetail),
    /// Remote repository API returned a non-success HTTP status.
    Api(Box<RemoteApiError>),
}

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

    /// Creates an [`IngestError::Io`] with message sanitized of control characters.
    #[cold]
    pub(crate) fn sanitized_io(kind: io::ErrorKind, message: String) -> Self {
        Self::Io(io::Error::new(kind, sanitize_single_line(message)))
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
            Self::Api(error) => write!(f, "remote API error: {error}"),
        }
    }
}

impl std::error::Error for IngestError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::remote::api_error;
    use crate::core::source::RemoteProvider;

    #[test]
    fn display_matches_each_variant() {
        let wrapped = IngestError::Domain(DomainError::usage("bad flag"));
        assert!(
            matches!(&wrapped, IngestError::Domain(DomainError::Usage(message)) if message == "bad flag"),
            "{wrapped:?}"
        );
        let cases: [(IngestError, String); 4] = [
            (
                IngestError::Api(Box::new(api_error(
                    RemoteProvider::Github,
                    500,
                    b"boom",
                    None,
                    false,
                ))),
                "remote API error: HTTP 500: boom".into(),
            ),
            (wrapped, "bad flag".into()),
            (
                IngestError::Io(io::Error::other("disk")),
                "filesystem error: disk".into(),
            ),
            (
                IngestError::http("timeout"),
                "remote request failed: timeout".into(),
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
    }
}
