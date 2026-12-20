//! Remote repository collection orchestration: tarball URL, HTTP stream, and archive ingestion.

mod archive;
mod client;

use std::borrow::Cow;

use crate::core::policy::{ExcludePatterns, Limits, REMOTE_METADATA_BODY_BYTES};
use crate::core::remote::{FetchPlan, codeberg_archive_url, parse_default_branch};
use crate::core::selector::Collection;
use crate::core::source::{RemoteSource, Subpath};
use crate::shell::error::IngestError;

/// Collects files from a remote repository via streaming tarball download.
pub(super) fn collect(
    api_base: &str,
    target: &RemoteSource,
    subpath: Option<&Subpath>,
    exclude: &ExcludePatterns,
    limits: Limits,
) -> Result<Collection, IngestError> {
    let provider = target.provider();
    let reference = target.reference.as_deref();
    let (url, effective_ref): (String, Option<Cow<'_, str>>) =
        match FetchPlan::for_source(target, api_base, subpath) {
            FetchPlan::Archive(url) => (url, reference.map(Cow::Borrowed)),
            FetchPlan::ResolveDefaultBranch {
                metadata_url,
                owner,
            } => {
                let bytes =
                    client::fetch_bytes(provider, &metadata_url, REMOTE_METADATA_BODY_BYTES)?
                        .ok_or_else(|| {
                            IngestError::invalid_metadata(
                                "remote repository metadata exceeds size limit",
                            )
                        })?;
                let branch = (*parse_default_branch(&bytes)?).to_owned();
                let url = codeberg_archive_url(api_base, owner, &target.repo, &branch);
                (url, Some(Cow::Owned(branch)))
            }
        };
    let reader = client::stream_url(provider, &url)?;
    let label = target.repo_url();
    archive::collect(
        reader,
        label,
        effective_ref.as_deref(),
        subpath,
        exclude,
        limits,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::testing::{MockServer, gzip_tarball, http_response, tarball_response};
    use tar::EntryType;

    #[test]
    fn collect_handles_remote_tarball_errors_and_stream_drops() {
        use crate::core::source::{GitRef, RemoteHost, UrlSegment};

        let gz_basic = gzip_tarball(&[("repo-root/file.txt", b"hello github", EntryType::Regular)]);
        let gz_pax = gzip_tarball(&[
            (
                "pax_global_header",
                b"52 comment=c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950\n",
                EntryType::XGlobalHeader,
            ),
            ("repo-root/src/main.rs", b"fn main() {}", EntryType::Regular),
            ("repo-root/app.log", b"ignored log", EntryType::Regular),
        ]);
        let truncated = gz_basic[..16].to_vec();
        let server = MockServer::spawn(4, move |index, _req, _port| match index {
            0 => tarball_response(&gz_basic),
            1 => tarball_response(&gz_pax),
            2 => http_response("404 Not Found", &[], b"not found"),
            _ => {
                let mut response =
                    b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n"
                        .to_vec();
                response.extend_from_slice(&truncated);
                response
            }
        });

        let owner = UrlSegment::repo_owner("test-owner").unwrap();
        let repo = UrlSegment::repo_name("test-repo").unwrap();
        let gh = |reference: Option<&str>| RemoteSource {
            host: RemoteHost::Github(owner.clone()),
            repo: repo.clone(),
            reference: reference.map(|r| GitRef::new(r).unwrap()),
        };
        let basic = collect_remote(&server, &gh(Some("main")), &ExcludePatterns::default())
            .expect("github collection succeeds");
        assert_eq!(basic.label, "https://github.com/test-owner/test-repo");
        assert_eq!(basic.revision.as_deref(), Some("main"));
        let basic_files: Vec<_> = basic.iter().map(|file| (file.path, file.content)).collect();
        assert_eq!(basic_files, [("file.txt", "hello github")]);

        let exclude = ExcludePatterns::new(["*.log"]).expect("valid exclude");
        let with_pax = collect_remote(&server, &gh(Some("feature/x")), &exclude)
            .expect("github collection succeeds");
        assert_eq!(
            with_pax.revision.as_deref(),
            Some("c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950")
        );
        let pax_files: Vec<_> = with_pax.iter().map(|file| file.path).collect();
        assert_eq!(pax_files, ["src/main.rs"]);

        let Err(api_err) = collect_remote(&server, &gh(None), &ExcludePatterns::default()) else {
            panic!("expected 404 to fail collection");
        };
        assert!(matches!(api_err, IngestError::Api(_)), "{api_err}");

        let Err(http_err) = collect_remote(&server, &gh(None), &ExcludePatterns::default()) else {
            panic!("expected mid-body stream drop to fail");
        };
        assert!(matches!(http_err, IngestError::Http(_)), "{http_err}");

        let requests = server.join();
        assert_eq!(requests.len(), 4);
        assert!(requests[0].contains("/repos/test-owner/test-repo/tarball/main"));
        assert!(requests[1].contains("/repos/test-owner/test-repo/tarball/feature%2Fx"));
        assert_eq!(
            requests[2].split_ascii_whitespace().nth(1),
            Some("/repos/test-owner/test-repo/tarball")
        );
    }

    #[test]
    fn collect_handles_gitlab_tarball() {
        use crate::core::source::{GitRef, GitlabNamespace, RemoteHost, UrlSegment};

        let gz_pax_gl = gzip_tarball(&[
            (
                "pax_global_header",
                b"52 comment=c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950\n",
                EntryType::XGlobalHeader,
            ),
            ("repo-root/src/main.rs", b"fn main() {}", EntryType::Regular),
            ("repo-root/app.log", b"ignored log", EntryType::Regular),
        ]);
        let exclude = ExcludePatterns::new(["*.log"]).expect("valid exclude");
        let gl_server =
            MockServer::spawn(1, move |_index, _req, _port| tarball_response(&gz_pax_gl));
        let gl_ns = GitlabNamespace::new("group/sub").unwrap();
        let gl_repo = UrlSegment::repo_name("my-proj").unwrap();
        let gl_target = RemoteSource {
            host: RemoteHost::Gitlab(gl_ns),
            repo: gl_repo,
            reference: Some(GitRef::new("main").unwrap()),
        };
        let gl_res =
            collect_remote(&gl_server, &gl_target, &exclude).expect("gitlab collection succeeds");
        assert_eq!(gl_res.label, "https://gitlab.com/group/sub/my-proj");
        assert_eq!(
            gl_res.revision.as_deref(),
            Some("c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950")
        );
        let gl_requests = gl_server.join();
        assert!(
            gl_requests[0]
                .contains("/projects/group%2Fsub%2Fmy-proj/repository/archive.tar.gz?sha=main")
        );
    }

    #[test]
    fn collect_handles_codeberg_with_explicit_and_default_ref() {
        use crate::core::source::{GitRef, RemoteHost, UrlSegment};

        let gz_cb = gzip_tarball(&[(
            "repo-trunk/src/lib.rs",
            b"pub fn ok() {}",
            EntryType::Regular,
        )]);
        let cb_server = MockServer::spawn(3, move |index, _req, _port| match index {
            1 => http_response(
                "200 OK",
                &[("Content-Type", "application/json")],
                br#"{"default_branch":"trunk"}"#,
            ),
            _ => tarball_response(&gz_cb),
        });
        let owner = UrlSegment::repo_owner("forge").unwrap();
        let repo = UrlSegment::repo_name("app").unwrap();

        let explicit = collect_remote(
            &cb_server,
            &RemoteSource {
                host: RemoteHost::Codeberg(owner.clone()),
                repo: repo.clone(),
                reference: Some(GitRef::new("v1.0").unwrap()),
            },
            &ExcludePatterns::default(),
        )
        .expect("explicit ref collection succeeds");
        assert_eq!(explicit.label, "https://codeberg.org/forge/app");
        assert_eq!(explicit.revision.as_deref(), Some("v1.0"));

        let default_ref = collect_remote(
            &cb_server,
            &RemoteSource {
                host: RemoteHost::Codeberg(owner),
                repo,
                reference: None,
            },
            &ExcludePatterns::default(),
        )
        .expect("default branch lookup + collection succeeds");
        assert_eq!(default_ref.label, "https://codeberg.org/forge/app");
        assert_eq!(default_ref.revision.as_deref(), Some("trunk"));

        let requests = cb_server.join();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].contains("/repos/forge/app/archive/v1.0.tar.gz"));
        assert_eq!(
            requests[1].split_ascii_whitespace().nth(1),
            Some("/repos/forge/app")
        );
        assert!(requests[2].contains("/repos/forge/app/archive/trunk.tar.gz"));
    }

    fn collect_remote(
        server: &MockServer,
        source: &RemoteSource,
        exclude: &ExcludePatterns,
    ) -> Result<Collection, IngestError> {
        collect(&server.url(""), source, None, exclude, Limits::default())
    }
}
