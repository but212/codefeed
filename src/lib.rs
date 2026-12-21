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
//! use codefeed::{ingest, OutputTarget, RunConfig, Source};
//!
//! let config = RunConfig::new(
//!     Source::Local(PathBuf::from(".")),
//!     OutputTarget::Stdout,
//! );
//!
//! let report = ingest(&config).expect("ingestion succeeded");
//! println!("Processed {} files (~{} tokens)", report.included_files, report.estimated_tokens);
//! ```

pub(crate) mod core;
pub(crate) mod shell;

pub use core::{
    DigestFormat, DomainError, ErrorDetail, ExcludePatterns, GitRef, GitlabNamespace, IngestReport,
    LimitExceededError, Limits, OutputTarget, RemoteApiError, RemoteHost, RemoteSource, RunConfig,
    Source, Subpath, UrlSegment,
};
pub use shell::error::{IngestError, IoError};
pub use shell::ingest;

#[doc(hidden)]
pub mod cli {
    pub use crate::shell::cli::run_cli;
}
