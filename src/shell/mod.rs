//! Imperative shell: process, filesystem, network, and orchestration feeding `crate::core`.

use crate::core::github::GITHUB_API_BASE_URL;
use crate::core::model::{IngestReport, RunConfig};
use crate::core::source::Source;

pub(crate) mod cli;
mod error;
mod github;
mod local;
mod output;
#[cfg(test)]
mod testing;

pub use error::IngestError;

/// Writes one line to stderr. A closed stderr is not an error, so the failure is dropped.
fn write_stderr_line(line: impl std::fmt::Display) {
    use std::io::Write as _;
    let stderr = std::io::stderr();
    let mut lock = stderr.lock();
    let _ = writeln!(lock, "{line}");
}

/// Executes the end-to-end repository ingestion pipeline (collect, render, deliver).
///
/// Delivers output only after rendering succeeds; file replacement is atomic, while a stdout
/// failure can leave a partial stream.
///
/// # Errors
///
/// Returns [`IngestError`] on invalid sources, budget/size limit overflow, I/O errors, or network errors.
pub fn ingest(config: &RunConfig) -> Result<IngestReport, IngestError> {
    ingest_from(config, GITHUB_API_BASE_URL)
}

/// [`ingest`] with the GitHub API origin passed in, so tests can serve GitHub sources locally.
fn ingest_from(config: &RunConfig, github_api_base: &str) -> Result<IngestReport, IngestError> {
    let resolved_output = output::resolve_output_target(&config.output)?;

    let collection = match &config.source {
        Source::Local(path) => local::collect(path, &resolved_output, &config.exclude)?,
        Source::Github {
            owner,
            repo,
            reference,
        } => github::collect(
            github_api_base,
            owner,
            repo,
            reference.as_deref(),
            &config.exclude,
        )?,
    };

    let included_files = collection.files.len();
    let skipped_files = collection.skipped;
    let rendered = collection.render(config.format)?;
    output::deliver(&resolved_output, &rendered.bytes)?;

    Ok(IngestReport {
        output: config.output.clone(),
        included_files,
        skipped_files,
        estimated_tokens: rendered.estimated_tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::model::{DigestFormat, OutputTarget};
    use crate::core::source::GitRef;
    use crate::shell::testing::{MockServer, gzip_tarball, tarball_response, temp_dir};
    use std::fs;
    use tar::EntryType;

    #[test]
    fn ingest_report_output_keeps_the_requested_path() -> Result<(), Box<dyn std::error::Error>> {
        let root = temp_dir("report_requested_path")?;
        fs::write(root.join("main.rs"), "fn main() {}")?;
        // `.` is not normalized away: the report names the destination exactly as requested.
        let requested = root.join(".").join("digest.txt");
        let config = RunConfig::new(
            Source::Local(root.to_path_buf()),
            OutputTarget::File(requested.clone()),
            DigestFormat::Text,
        );

        let report = ingest(&config)?;

        assert_eq!(report.output, OutputTarget::File(requested));
        Ok(())
    }

    #[test]
    fn invalid_gzip_trailers_leave_the_output_untouched() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = temp_dir("invalid_gzip_trailer")?;
        let output = root.join("digest.txt");
        let intact = gzip_tarball(&[("repo-root/main.rs", b"fn main() {}", EntryType::Regular)]);
        let mut bad_crc = intact.clone();
        bad_crc[intact.len() - 8] ^= 1;
        let truncated = intact[..intact.len() - 8].to_vec();
        let source = Source::github("owner", "repo", None)?;
        let config = RunConfig::new(
            source,
            OutputTarget::File(output.clone()),
            DigestFormat::Text,
        );

        let later_bad_crc = [intact.as_slice(), bad_crc.as_slice()].concat();
        let later_truncated = [intact.as_slice(), truncated.as_slice()].concat();
        for archive in [bad_crc, truncated, later_bad_crc, later_truncated] {
            for previous in [None, Some("previous digest")] {
                if let Some(contents) = previous {
                    fs::write(&output, contents)?;
                }
                let gz = archive.clone();
                let server = MockServer::spawn(1, move |_index, _req, _port| tarball_response(&gz));
                let result = ingest_from(&config, &server.url(""));
                server.join();
                assert!(matches!(result, Err(IngestError::Http(_))), "{result:?}");
                if let Some(contents) = previous {
                    assert_eq!(fs::read_to_string(&output)?, contents);
                    fs::remove_file(&output)?;
                } else {
                    assert!(!output.exists(), "failed collection must not create output");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn ingest_github_source_succeeds() {
        let gz = gzip_tarball(&[("repo-root/main.rs", b"fn main() {}", EntryType::Regular)]);
        let server = MockServer::spawn(1, move |_index, _req, _port| tarball_response(&gz));

        let source = Source::github("owner", "repo", Some(GitRef::new("v1.0.0").unwrap())).unwrap();

        let config = RunConfig::new(source, OutputTarget::Stdout, DigestFormat::Text);

        let report =
            ingest_from(&config, &server.url("")).expect("ingest should succeed for github source");

        assert_eq!(report.included_files, 1);
        assert_eq!(report.skipped_files, 0);

        assert_eq!(server.join().len(), 1);
    }

    #[test]
    fn ingest_fails_fast_on_directory_output_target() -> Result<(), Box<dyn std::error::Error>> {
        let root = temp_dir("dir_output")?;
        let out_dir = root.join("out_dir");
        fs::create_dir(&out_dir)?;
        let missing_source = root.join("does_not_exist");
        let suffixed_out = std::path::PathBuf::from(format!("{}/", root.join("out").display()));

        for (output_target, expected_msg) in [
            (OutputTarget::File(out_dir), "output path is a directory"),
            (
                OutputTarget::File(suffixed_out),
                "output path has no filename",
            ),
        ] {
            let config = RunConfig::new(
                Source::Local(missing_source.clone()),
                output_target,
                DigestFormat::Text,
            );
            let err = ingest(&config).expect_err("directory output target must fail fast");
            assert!(
                err.to_string().contains(expected_msg),
                "expected {expected_msg:?}, got: {err}"
            );
        }
        Ok(())
    }
}
