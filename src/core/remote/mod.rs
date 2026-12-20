//! Remote HTTP API protocol: URL/token helpers, retry policy, and metadata parsing.

pub(crate) mod archive;
mod metadata;
mod retry;

use std::fmt::Write as _;

pub(crate) use metadata::parse_default_branch;
pub use retry::RemoteApiError;
pub(crate) use retry::{
    RateLimitHeaders, RequestOutcome, api_error, next_retry_delay, retry_warning,
};

use zeroize::Zeroizing;

use crate::core::source::{
    GitlabNamespace, RemoteHost, RemoteProvider, RemoteSource, Subpath, UrlSegment,
};

/// Download plan for a remote source, encoding the Codeberg default-branch resolution step in the
/// type system so archive URL construction never panics.
pub(crate) enum FetchPlan<'a> {
    /// Archive download URL is immediately known (GitHub, GitLab, or Codeberg with explicit ref).
    Archive(String),
    /// Codeberg without an explicit ref must fetch repository metadata first to resolve the
    /// default branch before constructing the archive URL.
    ResolveDefaultBranch {
        metadata_url: String,
        owner: &'a UrlSegment,
    },
}

impl<'a> FetchPlan<'a> {
    /// Builds the download plan for `source` against `api_base`.
    #[must_use]
    pub(crate) fn for_source(
        source: &'a RemoteSource,
        api_base: &str,
        subpath: Option<&Subpath>,
    ) -> Self {
        match &source.host {
            RemoteHost::Github(owner) => Self::Archive(github_archive_url(
                api_base,
                owner,
                &source.repo,
                source.reference.as_deref(),
            )),
            RemoteHost::Gitlab(namespace) => Self::Archive(gitlab_archive_url(
                api_base,
                namespace,
                &source.repo,
                source.reference.as_deref(),
                subpath,
            )),
            RemoteHost::Codeberg(owner) => match source.reference.as_deref() {
                Some(reference) => Self::Archive(codeberg_archive_url(
                    api_base,
                    owner,
                    &source.repo,
                    reference,
                )),
                None => Self::ResolveDefaultBranch {
                    metadata_url: repo_metadata_url(api_base, owner, &source.repo),
                    owner,
                },
            },
        }
    }
}

/// Origin-bound authentication state pairing permitted headers with whether a token was sent (I-06).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestAuth<'a> {
    /// Request targets the provider's trusted API origin, optionally carrying a bearer token.
    Api { token: Option<&'a str> },
    /// Request targets an external/untrusted origin; no provider headers or tokens are sent.
    External,
}

impl<'a> RequestAuth<'a> {
    /// Pairs `api_origin` with an optional token so external origins can never appear authenticated.
    #[must_use]
    pub(crate) const fn new(api_origin: bool, token: Option<&'a str>) -> Self {
        if api_origin {
            Self::Api { token }
        } else {
            Self::External
        }
    }

    /// Returns `true` only when a bearer token is actually attached to a trusted API request.
    #[must_use]
    pub(crate) const fn is_authenticated(&self) -> bool {
        matches!(self, Self::Api { token: Some(_) })
    }

    /// Headers permitted for this request origin (I-06). The shell resolves the token via
    /// [`resolve_token_with`], never inside the core.
    #[must_use]
    pub(crate) fn headers(&self, provider: RemoteProvider) -> Vec<(&'static str, &'a str)> {
        match *self {
            Self::Api { token } => provider
                .api_headers()
                .iter()
                .copied()
                .chain(token.map(|value| ("Authorization", value)))
                .collect(),
            Self::External => Vec::new(),
        }
    }
}

/// Resolves the first non-blank bearer token from `env_vars` using `lookup`.
pub(crate) fn resolve_token_with<F, S>(
    env_vars: &[&str],
    mut lookup: F,
) -> Option<Zeroizing<String>>
where
    F: FnMut(&str) -> Option<S>,
    S: AsRef<str>,
{
    env_vars
        .iter()
        .find_map(|key| format_bearer_token(lookup(key)?.as_ref()))
}

/// Repository metadata API URL (`GET /repos/{owner}/{repo}`), used for GitHub and Codeberg.
#[must_use]
fn repo_metadata_url(base: &str, owner: &UrlSegment, repo: &UrlSegment) -> String {
    let mut url = format!("{base}/repos/");
    push_percent_encoded(&mut url, owner);
    url.push('/');
    push_percent_encoded(&mut url, repo);
    url
}

/// Constructs the GitHub tarball download URL under `base`.
#[must_use]
fn github_archive_url(
    base: &str,
    owner: &UrlSegment,
    repo: &UrlSegment,
    reference: Option<&str>,
) -> String {
    let mut url = repo_metadata_url(base, owner, repo);
    url.push_str("/tarball");
    if let Some(reference) = reference {
        url.push('/');
        push_percent_encoded(&mut url, reference);
    }
    url
}

/// Constructs the GitLab archive download URL under `base`.
#[must_use]
fn gitlab_archive_url(
    base: &str,
    namespace: &GitlabNamespace,
    repo: &UrlSegment,
    reference: Option<&str>,
    subpath: Option<&Subpath>,
) -> String {
    let mut url = format!("{base}/projects/");
    push_percent_encoded(&mut url, namespace);
    url.push_str("%2F");
    push_percent_encoded(&mut url, repo);
    url.push_str("/repository/archive.tar.gz");

    let mut sep = '?';
    if let Some(reference) = reference {
        url.push(sep);
        url.push_str("sha=");
        push_percent_encoded(&mut url, reference);
        sep = '&';
    }
    if let Some(subpath) = subpath {
        url.push(sep);
        url.push_str("path=");
        push_percent_encoded(&mut url, subpath);
    }
    url
}

/// Constructs the Codeberg archive download URL under `base` for a resolved `reference`.
#[must_use]
pub(crate) fn codeberg_archive_url(
    base: &str,
    owner: &UrlSegment,
    repo: &UrlSegment,
    reference: &str,
) -> String {
    let mut url = repo_metadata_url(base, owner, repo);
    url.push_str("/archive/");
    push_percent_encoded(&mut url, reference);
    url.push_str(".tar.gz");
    url
}

/// Returns `true` when `url` targets the trusted API origin for `provider`.
#[must_use]
pub(crate) fn is_api_url(provider: RemoteProvider, url: &str) -> bool {
    let base = provider.api_base_url();
    url.strip_prefix(base)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Returns `true` when a `Content-Type` header value has media type `text/html`.
#[must_use]
pub(crate) fn is_html_content_type(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|ct| {
        let media_type = ct.split(';').next().unwrap_or(ct).trim();
        media_type.eq_ignore_ascii_case("text/html")
    })
}

/// Normalizes a raw token string into a `Bearer <token>` header value, returning `None` if blank.
#[must_use]
fn format_bearer_token(raw: &str) -> Option<Zeroizing<String>> {
    let trimmed = raw.trim_ascii();
    (!trimmed.is_empty()).then(|| Zeroizing::new(format!("Bearer {trimmed}")))
}

fn push_percent_encoded(url: &mut String, segment: &str) {
    for b in segment.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            url.push(b as char);
        } else {
            let _ = write!(url, "%{b:02X}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_classification_identifies_api_origins_correctly() {
        let github_cases = [
            ("https://api.github.com/repos/owner/repo", true),
            ("https://api.github.com", true),
            (
                "https://raw.githubusercontent.com/owner/repo/main/lib.rs",
                false,
            ),
            ("https://raw.githubusercontent.com", false),
            ("https://api.github.com.evil.example/x", false),
            ("https://api.github.com@evil.example/x", false),
            ("http://127.0.0.1:8080/repos/owner/repo", false),
            ("https://codeload.github.com/foo/bar", false),
            (
                "https://gitlab.com/api/v4/projects/a%2Fb/repository/archive.tar.gz",
                false,
            ),
        ];
        for (url, expected) in github_cases {
            assert_eq!(
                is_api_url(RemoteProvider::Github, url),
                expected,
                "unexpected GitHub API origin classification for: {url}"
            );
        }

        let gitlab_cases = [
            (
                "https://gitlab.com/api/v4/projects/a%2Fb/repository/archive.tar.gz",
                true,
            ),
            ("https://gitlab.com/api/v4", true),
            ("https://gitlab.com/api/v4.evil.example/x", false),
            ("https://gitlab.com/users/sign_in", false),
            ("https://api.github.com/repos/owner/repo", false),
        ];
        for (url, expected) in gitlab_cases {
            assert_eq!(
                is_api_url(RemoteProvider::Gitlab, url),
                expected,
                "unexpected GitLab API origin classification for: {url}"
            );
        }

        let codeberg_cases = [
            (
                "https://codeberg.org/api/v1/repos/owner/repo/archive/main.tar.gz",
                true,
            ),
            ("https://codeberg.org/api/v1", true),
            ("https://codeberg.org/api/v1.evil.example/x", false),
            ("https://codeberg.org/owner/repo", false),
            ("https://api.github.com/repos/owner/repo", false),
        ];
        for (url, expected) in codeberg_cases {
            assert_eq!(
                is_api_url(RemoteProvider::Codeberg, url),
                expected,
                "unexpected Codeberg API origin classification for: {url}"
            );
        }
    }

    #[test]
    fn builds_repository_and_tarball_urls() {
        let name = |s: &str| UrlSegment::repo_name(s).unwrap();
        let owner = |s: &str| UrlSegment::repo_owner(s).unwrap();
        let ns = |s: &str| GitlabNamespace::new(s).unwrap();

        assert_eq!(
            RemoteSource {
                host: RemoteHost::Github(owner("but212")),
                repo: name("codefeed"),
                reference: None,
            }
            .repo_url(),
            "https://github.com/but212/codefeed"
        );
        assert_eq!(
            RemoteSource {
                host: RemoteHost::Gitlab(ns("group/sub")),
                repo: name("repo"),
                reference: None,
            }
            .repo_url(),
            "https://gitlab.com/group/sub/repo"
        );
        assert_eq!(
            RemoteSource {
                host: RemoteHost::Codeberg(owner("forge")),
                repo: name("repo"),
                reference: None,
            }
            .repo_url(),
            "https://codeberg.org/forge/repo"
        );
        assert_eq!(
            repo_metadata_url(
                RemoteProvider::Codeberg.api_base_url(),
                &owner("forge"),
                &name("repo"),
            ),
            "https://codeberg.org/api/v1/repos/forge/repo"
        );
        assert_eq!(
            codeberg_archive_url(
                RemoteProvider::Codeberg.api_base_url(),
                &owner("forge"),
                &name("repo"),
                "feature/1",
            ),
            "https://codeberg.org/api/v1/repos/forge/repo/archive/feature%2F1.tar.gz"
        );
        assert_eq!(
            github_archive_url(
                RemoteProvider::Github.api_base_url(),
                &owner("rust-lang"),
                &name("cargo"),
                None,
            ),
            "https://api.github.com/repos/rust-lang/cargo/tarball"
        );
        assert_eq!(
            github_archive_url(
                RemoteProvider::Github.api_base_url(),
                &owner("rust-lang"),
                &name("cargo"),
                Some("main"),
            ),
            "https://api.github.com/repos/rust-lang/cargo/tarball/main"
        );
        assert_eq!(
            github_archive_url(
                RemoteProvider::Github.api_base_url(),
                &owner("owner"),
                &name("repo"),
                Some("feature/test"),
            ),
            "https://api.github.com/repos/owner/repo/tarball/feature%2Ftest"
        );
        assert_eq!(
            github_archive_url(
                "http://127.0.0.1:8080",
                &owner("owner"),
                &name("repo"),
                Some("main"),
            ),
            "http://127.0.0.1:8080/repos/owner/repo/tarball/main"
        );
        assert_eq!(
            gitlab_archive_url(
                RemoteProvider::Gitlab.api_base_url(),
                &ns("group/sub"),
                &name("repo"),
                None,
                None,
            ),
            "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/repository/archive.tar.gz"
        );
        assert_eq!(
            gitlab_archive_url(
                RemoteProvider::Gitlab.api_base_url(),
                &ns("group/sub"),
                &name("repo"),
                Some("feature/1"),
                None,
            ),
            "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/repository/archive.tar.gz?sha=feature%2F1"
        );
        assert_eq!(
            gitlab_archive_url(
                RemoteProvider::Gitlab.api_base_url(),
                &ns("group/sub"),
                &name("repo"),
                None,
                Some(&Subpath::new("crates/core").unwrap()),
            ),
            "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/repository/archive.tar.gz?path=crates%2Fcore"
        );
        assert_eq!(
            gitlab_archive_url(
                RemoteProvider::Gitlab.api_base_url(),
                &ns("group/sub"),
                &name("repo"),
                Some("main"),
                Some(&Subpath::new("crates/core").unwrap()),
            ),
            "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/repository/archive.tar.gz?sha=main&path=crates%2Fcore"
        );
    }

    #[test]
    fn encodes_tarball_url_components() {
        const PREFIX: &str = "https://api.github.com/repos/o/r/tarball/";
        let name = |s: &str| UrlSegment::repo_name(s).unwrap();
        let owner = |s: &str| UrlSegment::repo_owner(s).unwrap();

        let o = owner("o");
        let r = name("r");
        for byte in 0..128u8 {
            let c = char::from(byte);
            let expected = if c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~') {
                c.to_string()
            } else {
                format!("%{byte:02X}")
            };
            assert_eq!(
                github_archive_url(
                    RemoteProvider::Github.api_base_url(),
                    &o,
                    &r,
                    Some(&c.to_string()),
                ),
                format!("{PREFIX}{expected}"),
                "{c:?}"
            );
        }
        assert_eq!(
            github_archive_url(
                RemoteProvider::Github.api_base_url(),
                &o,
                &r,
                Some("\u{e9}")
            ),
            format!("{PREFIX}%C3%A9")
        );
        assert_eq!(
            github_archive_url(
                RemoteProvider::Github.api_base_url(),
                &owner("caf\u{e9}"),
                &name("repo"),
                None,
            ),
            "https://api.github.com/repos/caf%C3%A9/repo/tarball"
        );
        let encoded_repo = concat!("r{", "c}");
        assert_eq!(
            github_archive_url(
                RemoteProvider::Github.api_base_url(),
                &owner("a<b>"),
                &name(encoded_repo),
                Some("v1"),
            ),
            "https://api.github.com/repos/a%3Cb%3E/r%7Bc%7D/tarball/v1"
        );
    }

    #[test]
    fn resolves_token_with_correct_precedence_and_trimming() {
        use std::collections::HashMap;

        let mock_env = |map: HashMap<&'static str, &'static str>| {
            move |key: &str| map.get(key).copied().map(String::from)
        };

        let github_vars = RemoteProvider::Github.token_env_vars();
        let gitlab_vars = RemoteProvider::Gitlab.token_env_vars();
        let codeberg_vars = RemoteProvider::Codeberg.token_env_vars();

        let env = HashMap::from([("GITHUB_TOKEN", "token_a"), ("GH_TOKEN", "token_b")]);
        assert_eq!(
            resolve_token_with(github_vars, mock_env(env)),
            Some(Zeroizing::new("Bearer token_a".into()))
        );

        let env = HashMap::from([("GH_TOKEN", "token_b")]);
        assert_eq!(
            resolve_token_with(github_vars, mock_env(env)),
            Some(Zeroizing::new("Bearer token_b".into()))
        );

        let env = HashMap::from([("GITHUB_TOKEN", "   "), ("GH_TOKEN", "valid_token")]);
        assert_eq!(
            resolve_token_with(github_vars, mock_env(env)),
            Some(Zeroizing::new("Bearer valid_token".into()))
        );

        let env = HashMap::from([("GITHUB_TOKEN", "")]);
        assert_eq!(resolve_token_with(github_vars, mock_env(env)), None);

        let env = HashMap::new();
        assert_eq!(resolve_token_with(github_vars, mock_env(env)), None);

        let gitlab_env = HashMap::from([("GITLAB_TOKEN", "gitlab_a"), ("GL_TOKEN", "gitlab_b")]);
        assert_eq!(
            resolve_token_with(gitlab_vars, mock_env(gitlab_env)),
            Some(Zeroizing::new("Bearer gitlab_a".into()))
        );
        let gitlab_fallback = HashMap::from([("GL_TOKEN", "gitlab_b")]);
        assert_eq!(
            resolve_token_with(gitlab_vars, mock_env(gitlab_fallback)),
            Some(Zeroizing::new("Bearer gitlab_b".into()))
        );

        let cb_env = HashMap::from([("CODEBERG_TOKEN", "cb_tok")]);
        assert_eq!(
            resolve_token_with(codeberg_vars, mock_env(cb_env)),
            Some(Zeroizing::new("Bearer cb_tok".into()))
        );
    }

    #[test]
    fn request_auth_attaches_headers_and_auth_flag_only_for_api_origins() {
        let token = Some("Bearer test_token");

        let external = RequestAuth::new(false, token);
        assert!(!external.is_authenticated());
        assert_eq!(external.headers(RemoteProvider::Github), vec![]);

        let github_anon = RequestAuth::new(true, None);
        assert!(!github_anon.is_authenticated());
        assert_eq!(
            github_anon.headers(RemoteProvider::Github),
            vec![("X-Github-Api-Version", "2022-11-28")]
        );

        let github_authed = RequestAuth::new(true, token);
        assert!(github_authed.is_authenticated());
        assert_eq!(
            github_authed.headers(RemoteProvider::Github),
            vec![
                ("X-Github-Api-Version", "2022-11-28"),
                ("Authorization", "Bearer test_token"),
            ]
        );

        let gitlab_authed = RequestAuth::new(true, token);
        assert!(gitlab_authed.is_authenticated());
        assert_eq!(
            gitlab_authed.headers(RemoteProvider::Gitlab),
            vec![("Authorization", "Bearer test_token")]
        );

        let gitlab_anon = RequestAuth::new(true, None);
        assert!(!gitlab_anon.is_authenticated());
        assert_eq!(gitlab_anon.headers(RemoteProvider::Gitlab), vec![]);
    }

    #[test]
    fn classifies_html_content_type() {
        assert!(is_html_content_type(Some("text/html")));
        assert!(is_html_content_type(Some("TEXT/HTML")));
        assert!(is_html_content_type(Some("text/html; charset=utf-8")));
        assert!(is_html_content_type(Some(" text/html ")));
        assert!(!is_html_content_type(Some("application/json")));
        assert!(!is_html_content_type(Some("text/plain")));
        assert!(!is_html_content_type(None));
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;

        fn raw_token() -> impl Strategy<Value = String> {
            let ws = "[ \t\r\n\x0c]{0,4}";
            prop_oneof![
                1 => Just(String::new()),
                2 => ws,
                3 => (ws, "[!-~\\u{00A0}]{1,16}", ws)
                    .prop_map(|(lead, body, trail)| format!("{lead}{body}{trail}")),
                2 => any::<String>(),
            ]
        }

        proptest! {
            #![proptest_config(crate::core::proptest_config())]

            #[test]
            fn format_bearer_token_trims_ascii_and_rejects_blank(raw in raw_token()) {
                let trimmed = raw.trim_ascii();
                let expected = (!trimmed.is_empty()).then(|| Zeroizing::new(format!("Bearer {trimmed}")));
                prop_assert_eq!(format_bearer_token(&raw), expected);
            }
        }
    }
}
