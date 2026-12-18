//! Imperative shell failure domain: top-level [`IngestError`] and sanitized I/O constructors.

use std::fmt::{Display, Formatter};
use std::io;
use std::path::Path;

use crate::core::error::{DomainError, ErrorDetail, sanitize_single_line};
use crate::core::remote::RemoteApiError;

/// Error returned by ingestion. Domain rule failures stay in [`DomainError`]; effect failures
/// (filesystem, network) are added here by the shell, so core never constructs them.
#[derive(Debug)]
#[non_exhaustive]
pub enum IngestError {
    /// A domain rule rejected the input or the collected repository.
    Domain(DomainError),
    /// Local filesystem I/O failure.
    Io(io::Error),
    /// Network transport or connection failure contacting a remote repository host.
    Http(ErrorDetail),
    /// Remote repository API returned a non-success HTTP status.
    Api(Box<RemoteApiError>),
}

const _: () = assert!(size_of::<IngestError>() <= 40);

impl IngestError {
    /// Creates an [`IngestError::Io`] with message sanitized of control characters.
    pub(super) fn sanitized_io(kind: io::ErrorKind, message: String) -> Self {
        Self::Io(io::Error::new(kind, sanitize_single_line(message)))
    }

    /// I/O failure on `path`. Keeps the error kind and names the path, which a bare `io::Error` drops.
    pub(super) fn io_at(path: &Path, err: &io::Error) -> Self {
        Self::sanitized_io(err.kind(), format!("{}: {err}", path.display()))
    }
}

impl Display for IngestError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Domain(error) => write!(f, "{error}"),
            Self::Io(error) => write!(f, "filesystem error: {error}"),
            Self::Http(message) => write!(f, "remote request failed: {message}"),
            Self::Api(error) => write!(f, "remote API error: {error}"),
        }
    }
}

impl std::error::Error for IngestError {}

impl From<DomainError> for IngestError {
    fn from(error: DomainError) -> Self {
        Self::Domain(error)
    }
}
