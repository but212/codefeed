//! Remote repository collection orchestration: tarball URL, HTTP stream, and archive ingestion.

#[cfg(not(test))]
mod archive;
#[cfg(test)]
pub(in crate::shell) mod archive;
mod client;

use std::borrow::Cow;

use crate::core::policy::{ExcludePatterns, Limits, REMOTE_METADATA_BODY_BYTES};
use crate::core::remote::{
    RemoteTarget, codeberg_tarball_url, github_tarball_url, gitlab_tarball_url,
    parse_default_branch, repo_metadata_url, repository_url,
};
use crate::core::selector::CollectionResult;
use crate::core::source::Subpath;
use crate::shell::error::IngestError;

/// Collects files from a remote repository via streaming tarball download.
pub(super) fn collect(
    api_base: &str,
    target: RemoteTarget<'_>,
    reference: Option<&str>,
    subpath: Option<&Subpath>,
    exclude: &ExcludePatterns,
    limits: Limits,
) -> Result<CollectionResult, IngestError> {
    let provider = target.provider();
    let (url, effective_ref): (String, Option<Cow<'_, str>>) = match target {
        RemoteTarget::Github { owner, repo } => (
            github_tarball_url(api_base, owner, repo, reference),
            reference.map(Cow::Borrowed),
        ),
        RemoteTarget::Gitlab { namespace, repo } => (
            gitlab_tarball_url(api_base, namespace, repo, reference, subpath),
            reference.map(Cow::Borrowed),
        ),
        RemoteTarget::Codeberg { owner, repo } => {
            let effective = match reference {
                Some(r) => Cow::Borrowed(r),
                None => {
                    let meta_url = repo_metadata_url(api_base, owner, repo);
                    let bytes =
                        client::fetch_bytes(provider, &meta_url, REMOTE_METADATA_BODY_BYTES)?;
                    Cow::Owned((*parse_default_branch(&bytes)?).to_owned())
                }
            };
            let url = codeberg_tarball_url(api_base, owner, repo, &effective);
            (url, Some(effective))
        }
    };
    let reader = client::stream_url(provider, &url)?;
    let label = repository_url(target);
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
        use crate::core::source::{RepoName, RepoOwner};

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

        let owner = RepoOwner::new("test-owner").unwrap();
        let repo = RepoName::new("test-repo").unwrap();
        let target = RemoteTarget::Github {
            owner: &owner,
            repo: &repo,
        };
        let basic = collect(
            &server.url(""),
            target,
            Some("main"),
            None,
            &ExcludePatterns::default(),
            Limits::default(),
        )
        .expect("github collection succeeds");
        assert_eq!(basic.label, "https://github.com/test-owner/test-repo");
        assert_eq!(basic.revision.as_deref(), Some("main"));
        let basic_files: Vec<_> = basic
            .files
            .iter()
            .map(|file| (file.path, file.content))
            .collect();
        assert_eq!(basic_files, [("file.txt", "hello github")]);

        let exclude = ExcludePatterns::new(["*.log"]).expect("valid exclude");
        let with_pax = collect(
            &server.url(""),
            target,
            Some("feature/x"),
            None,
            &exclude,
            Limits::default(),
        )
        .expect("github collection succeeds");
        assert_eq!(
            with_pax.revision.as_deref(),
            Some("c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950")
        );
        let pax_files: Vec<_> = with_pax.files.iter().map(|file| file.path).collect();
        assert_eq!(pax_files, ["src/main.rs"]);

        let Err(api_err) = collect(
            &server.url(""),
            target,
            None,
            None,
            &ExcludePatterns::default(),
            Limits::default(),
        ) else {
            panic!("expected 404 to fail collection");
        };
        assert!(matches!(api_err, IngestError::Api(_)), "{api_err}");

        let Err(http_err) = collect(
            &server.url(""),
            target,
            None,
            None,
            &ExcludePatterns::default(),
            Limits::default(),
        ) else {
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
        use crate::core::source::{GitlabNamespace, RepoName};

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
        let gl_repo = RepoName::new("my-proj").unwrap();
        let gl_res = collect(
            &gl_server.url(""),
            RemoteTarget::Gitlab {
                namespace: &gl_ns,
                repo: &gl_repo,
            },
            Some("main"),
            None,
            &exclude,
            Limits::default(),
        )
        .expect("gitlab collection succeeds");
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
        use crate::core::source::{RepoName, RepoOwner};

        let gz_cb = gzip_tarball(&[(
            "repo-trunk/src/lib.rs",
            b"pub fn ok() {}",
            EntryType::Regular,
        )]);
        let cb_server = MockServer::spawn(3, move |index, _req, _port| match index {
            0 => tarball_response(&gz_cb),
            1 => http_response(
                "200 OK",
                &[("Content-Type", "application/json")],
                br#"{"default_branch":"trunk"}"#,
            ),
            _ => tarball_response(&gz_cb),
        });
        let owner = RepoOwner::new("forge").unwrap();
        let repo = RepoName::new("app").unwrap();

        let target = RemoteTarget::Codeberg {
            owner: &owner,
            repo: &repo,
        };
        let explicit = collect(
            &cb_server.url(""),
            target,
            Some("v1.0"),
            None,
            &ExcludePatterns::default(),
            Limits::default(),
        )
        .expect("explicit ref collection succeeds");
        assert_eq!(explicit.label, "https://codeberg.org/forge/app");
        assert_eq!(explicit.revision.as_deref(), Some("v1.0"));

        let default_ref = collect(
            &cb_server.url(""),
            target,
            None,
            None,
            &ExcludePatterns::default(),
            Limits::default(),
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
}
