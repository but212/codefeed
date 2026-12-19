//! Imperative shell: process, filesystem, network, and orchestration feeding `crate::core`.

use crate::core::config::{IngestReport, RunConfig};
use crate::core::remote::RemoteTarget;
use crate::core::render::render_collection;
use crate::core::source::Source;
use crate::shell::error::IngestError;

pub(crate) mod cli;
pub(crate) mod error;
mod io;
mod local;
mod output;
mod remote;
#[cfg(test)]
mod testing;

/// Executes the end-to-end repository ingestion pipeline (collect, render, deliver).
///
/// Delivers output only after rendering succeeds; file replacement is atomic, while a stdout
/// failure can leave a partial stream.
///
/// # Errors
///
/// Returns [`IngestError`] on invalid sources, budget/size limit overflow, I/O errors, or network errors.
pub fn ingest(config: &RunConfig) -> Result<IngestReport, IngestError> {
    ingest_from(config, None)
}

/// [`ingest`] with an optional API base override, so tests can serve remote sources locally.
fn ingest_from(
    config: &RunConfig,
    remote_api_base: Option<&str>,
) -> Result<IngestReport, IngestError> {
    let resolved_output = output::resolve_output_target(&config.output)?;

    let subpath = config.subpath.as_ref();
    let collect_remote = |target: RemoteTarget<'_>, reference: Option<&str>| {
        let base = remote_api_base.unwrap_or_else(|| target.provider().api_base_url());
        remote::collect(
            base,
            target,
            reference,
            subpath,
            &config.exclude,
            config.limits,
        )
    };
    let collection = match &config.source {
        Source::Local(path) => local::collect(
            path,
            subpath,
            resolved_output.file(),
            &config.exclude,
            config.limits,
        )?,
        Source::Github {
            owner,
            repo,
            reference,
        } => collect_remote(RemoteTarget::Github { owner, repo }, reference.as_deref())?,
        Source::Gitlab {
            namespace,
            repo,
            reference,
        } => collect_remote(
            RemoteTarget::Gitlab { namespace, repo },
            reference.as_deref(),
        )?,
        Source::Codeberg {
            owner,
            repo,
            reference,
        } => collect_remote(RemoteTarget::Codeberg { owner, repo }, reference.as_deref())?,
    };

    let included_files = collection.files.len();
    let skipped_files = collection.skipped;
    let rendered = render_collection(&collection, config.format, config.limits.max_output_size)?;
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

    use std::fs;
    use std::io as std_io;
    use std::path::Path;

    use tar::EntryType;

    use crate::core::config::{DigestFormat, OutputTarget};
    use crate::core::error::{DomainError, ErrorDetail};
    use crate::core::policy::{ExcludePatterns, Limits, MAX_FILE_SIZE_USIZE};
    use crate::core::remote::{Auth, api_error};
    use crate::core::source::{GitRef, RemoteProvider, RepoName, RepoOwner};
    use crate::shell::testing::{MockServer, TempDirGuard, gzip_tarball, tarball_response};

    #[test]
    fn user_exclusions_select_the_same_files_locally_and_from_an_archive()
    -> Result<(), Box<dyn std::error::Error>> {
        let oversized = vec![b'x'; MAX_FILE_SIZE_USIZE + 1];
        let entries: [(&str, &[u8]); 13] = [
            ("src/main.rs", b"fn main() {}"),
            ("src/app.log", b"log"),
            ("src/keep.log", b"keep"),
            // Binary body under an excluded dir verifies excluded entries are not counted as skipped.
            ("build/out.txt", b"\0\x01\x02"),
            ("build/keep.log", b"pruned"),
            ("lib/build/x.txt", b"x"),
            ("top", b"anchored"),
            ("lib/top", b"nested"),
            (".hidden", b"hidden"),
            ("Cargo.lock", b"[lockfile]"),
            (".env", b"SECRET=true"),
            ("oversized.txt", oversized.as_slice()),
            ("data.bin", b"\0\x01"),
        ];
        let exclude = ExcludePatterns::new(["build/", "*.log"])?
            .try_combine(ExcludePatterns::new(["!keep.log", "/top"])?)?;

        let root = TempDirGuard::new("differential_exclude")?;
        for (path, body) in entries {
            let file = root.join(path);
            fs::create_dir_all(file.parent().ok_or("entry has a parent")?)?;
            fs::write(file, body)?;
        }
        let local = local::collect(&root, None, None, &exclude, Limits::default())?;

        let names: Vec<String> = entries
            .iter()
            .map(|(path, _)| format!("repo-root/{path}"))
            .collect();
        let tar_entries: Vec<(&str, &[u8], EntryType)> = names
            .iter()
            .zip(entries)
            .map(|(name, (_, body))| (name.as_str(), body, EntryType::Regular))
            .collect();
        let tarball = gzip_tarball(&tar_entries);
        let server = MockServer::spawn(1, move |_index, _req, _port| tarball_response(&tarball));
        let owner = RepoOwner::new("owner")?;
        let repo = RepoName::new("repo")?;
        let remote = remote::collect(
            &server.url(""),
            RemoteTarget::Github {
                owner: &owner,
                repo: &repo,
            },
            None,
            None,
            &exclude,
            Limits::default(),
        )?;
        server.join();

        let local_paths: Vec<&str> = local.files.iter().map(|f| f.path).collect();
        let remote_paths: Vec<&str> = remote.files.iter().map(|f| f.path).collect();
        assert_eq!(local_paths, vec!["lib/top", "src/keep.log", "src/main.rs"]);
        assert_eq!(local_paths, remote_paths);
        assert_eq!(local.skipped, 2, "data.bin and oversized.txt are skipped");
        assert_eq!(local.skipped, remote.skipped);
        Ok(())
    }

    #[test]
    fn ingest_report_output_keeps_the_requested_path() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("report_requested_path")?;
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
        let root = TempDirGuard::new("invalid_gzip_trailer")?;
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
                let result = ingest_from(&config, Some(&server.url("")));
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

        let report = ingest_from(&config, Some(&server.url("")))
            .expect("ingest should succeed for github source");

        assert_eq!(report.included_files, 1);
        assert_eq!(report.skipped_files, 0);

        assert_eq!(server.join().len(), 1);
    }

    #[test]
    fn ingest_fails_fast_on_directory_output_target() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("dir_output")?;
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

    #[test]
    fn display_matches_each_variant() {
        let wrapped = IngestError::from(DomainError::usage("bad flag"));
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
                    Auth::Anonymous,
                ))),
                "remote API error: HTTP 500: boom".into(),
            ),
            (wrapped, "bad flag".into()),
            (
                IngestError::Io(std_io::Error::other("disk")),
                "filesystem error: disk".into(),
            ),
            (
                IngestError::Http(ErrorDetail::new("timeout")),
                "remote request failed: timeout".into(),
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.to_string(), expected);
        }

        let path = Path::new("test\x1b[31m\nfile\x07.rs");
        let io_err = std_io::Error::new(std_io::ErrorKind::NotFound, "not found");
        let err = IngestError::io_at(path, &io_err);
        let msg = err.to_string();
        assert!(!msg.contains('\x1b'));
        assert!(!msg.contains('\n'));
        assert!(!msg.contains('\x07'));
        assert!(msg.contains("test\u{FFFD}[31m file\u{FFFD}.rs: not found"));
    }

    #[test]
    fn ingest_respects_custom_limits() -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDirGuard::new("custom_limits")?;
        let out = root.join("digest.txt");
        fs::write(root.join("small.txt"), "ok")?;
        fs::write(root.join("large.txt"), "too-long-for-limit")?;
        fs::create_dir_all(root.join("a/b"))?;

        let mut config = RunConfig::new(
            Source::Local(root.to_path_buf()),
            OutputTarget::File(out),
            DigestFormat::Text,
        );
        config.limits.max_file_size = 5;
        config.limits.max_path_depth = 1;
        // Empty dir `a/b` at depth 2 does not fail (C1), and `large.txt` (> 5 bytes) is skipped.
        let report = ingest(&config)?;
        assert_eq!(report.included_files, 1);
        assert_eq!(report.skipped_files, 1);

        config.limits.max_file_count = 1;
        assert!(matches!(
            ingest(&config),
            Err(IngestError::Domain(DomainError::CandidateLimitExceeded(_)))
        ));
        Ok(())
    }
}
