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

/// Classifies a `/`-separated fixture path, panicking if ignored.
#[cfg(test)]
pub(crate) fn classify_test_path(raw: &[u8]) -> path::Candidate<()> {
    let exclude = policy::ExcludePatterns::default();
    let mut parts = raw.split(|&b| b == b'/');
    let mut leaf = parts.next().expect("non-empty path");
    let mut dir = path::AdmittedDir::root();
    for next in parts {
        dir = path::admit_dir(dir, leaf, &exclude).expect("non-ignored dir");
        leaf = next;
    }
    path::classify_leaf(&dir, leaf, &exclude, policy::MAX_PATH_DEPTH)
        .expect("within depth limit")
        .unwrap_or_else(|| panic!("expected non-ignored test path for {raw:?}"))
}

/// Builds a [`path::NormalizedPath`] from a `/`-separated fixture path, panicking if ignored or unstorable.
#[cfg(test)]
pub(crate) fn normalized_path(raw: &str) -> path::NormalizedPath {
    match classify_test_path(raw.as_bytes()) {
        path::Candidate::Valid(path, ()) => path,
        other => panic!("expected Valid test path for {raw:?}, got {other:?}"),
    }
}

pub(crate) mod archive;
pub(crate) mod cli;
pub(crate) mod config;
pub(crate) mod error;
pub(crate) mod path;
pub(crate) mod policy;
pub(crate) mod remote;
pub(crate) mod render;
pub(crate) mod selector;
pub(crate) mod source;
