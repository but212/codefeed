//! Functional core: pure domain logic with no I/O, clock, network, or entropy.
//!
//! Never depends on `shell`; purity rules and mutation exceptions live in
//! `docs/coding_convention.md` § 3.1.

/// Shared configuration for property tests: a fixed seed and no on-disk failure persistence, so runs
/// are reproducible and leave no `proptest-regressions/` files behind.
#[cfg(test)]
pub(crate) fn proptest_config() -> proptest::test_runner::Config {
    use proptest::test_runner::{Config, RngSeed};

    Config {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x00C0_DEFE_ED00_0001),
        ..Config::default()
    }
}

/// Builds a [`path::NormalizedPath`] from a `/`-separated fixture path, panicking if ignored or unstorable.
#[cfg(test)]
pub(crate) fn normalized_path(raw: &str) -> path::NormalizedPath {
    let exclude = policy::ExcludePatterns::default();
    match path::classify_segments(
        raw.as_bytes().split(|&b| b == b'/'),
        &exclude,
        policy::MAX_PATH_DEPTH,
    )
    .expect("within depth limit")
    .unwrap_or_else(|| panic!("expected non-ignored test path for {raw:?}"))
    {
        path::Candidate::Valid(path) => path,
        other @ path::Candidate::Unstorable => {
            panic!("expected Valid test path for {raw:?}, got {other:?}")
        }
    }
}

mod cli;
mod config;
mod error;
mod path;
mod policy;
mod remote;
mod render;
mod selector;
mod source;

// Public library API (re-exported by crate root).
pub use config::{DigestFormat, IngestReport, OutputTarget, RunConfig};
pub use error::{DomainError, ErrorDetail, LimitExceededError};
pub use path::Subpath;
pub use policy::{ExcludePatterns, Limits};
pub use remote::RemoteApiError;
pub use source::{GitRef, GitlabNamespace, RemoteHost, RemoteSource, Source, UrlSegment};

// Minimal runtime facade for `crate::shell`.
pub(crate) use cli::{CliAction, HELP, VERSION, completion_message, parse};
pub(crate) use error::sanitize_single_line;
pub(crate) use path::{AdmittedDir, Candidate, NormalizedPath, admit_dir, classify_leaf};
#[cfg(test)]
pub(crate) use policy::{MAX_ARCHIVE_BYTES, MAX_ARCHIVE_HEADER_BYTES, MAX_FILE_SIZE_USIZE};
pub(crate) use policy::{MAX_FILE_SIZE, compile_gitignore, is_ignored_by_layers};
pub(crate) use remote::{
    ARCHIVE_PAX_GLOBAL_BYTES, FetchPlan, MeterState, Overrun, REMOTE_ERROR_BODY_BYTES,
    REMOTE_METADATA_BODY_BYTES, RequestAuth, RetryDecision, ScopedEntryKind, TarEntry,
    TarEntryScope, check_response_content_type, classify_tar_entry, parse_default_branch,
    parse_pax_comment, provider_api_base_url,
};
#[cfg(test)]
pub(crate) use remote::{MAX_ATTEMPTS, MAX_RETRY_DELAY_MS, provider_token_env_vars};
pub(crate) use render::{
    RenderError, check_budget as check_render_budget, collection as render_collection,
    collection_with as render_collection_with,
};
pub(crate) use selector::{Collection, NulFreeBuf, Selector};
pub(crate) use source::RemoteProvider;
