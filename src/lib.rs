#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![warn(unreachable_pub)]
#![cfg_attr(not(test), warn(clippy::wildcard_imports))]
#![warn(clippy::unwrap_used)]
#![warn(clippy::missing_errors_doc)]
#![warn(clippy::missing_panics_doc)]

//! Converts local directories or GitHub/GitLab/Codeberg repositories into LLM prompt digests (text or XML).
//!
//! Built on Functional Core, Imperative Shell (FCIS):
//! - `core`: pure policy limits, filtering, ASCII tree rendering, and formatting.
//! - `shell`: file walking, HTTP tarball streaming, and atomic output writes.
//!
//! # Primary Entry Point
//!
//! Orchestrated via [`ingest`]:
//!
//! ```no_run
//! use std::path::PathBuf;
//! use codefeed::{ingest, DigestFormat, OutputTarget, RunConfig, Source};
//!
//! let config = RunConfig::new(
//!     Source::Local(PathBuf::from(".")),
//!     OutputTarget::Stdout,
//!     DigestFormat::Text,
//! );
//!
//! let report = ingest(&config).expect("ingestion succeeded");
//! println!("Processed {} files (~{} tokens)", report.included_files, report.estimated_tokens);
//! ```

pub(crate) mod core;
pub(crate) mod shell;

pub use core::config::{DigestFormat, IngestReport, OutputTarget, RunConfig};
pub use core::error::{DomainError, ErrorDetail, LimitExceededError};
pub use core::path::Subpath;
pub use core::policy::{ExcludePatterns, Limits};
pub use core::remote::RemoteApiError;
pub use core::source::{GitRef, GitlabNamespace, RemoteHost, RemoteSource, Source, UrlSegment};
pub use shell::error::IngestError;
pub use shell::ingest;

#[doc(hidden)]
pub mod cli {
    pub use crate::shell::cli::run_cli;
}
