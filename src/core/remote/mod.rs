//! Remote HTTP API protocol: URL/token helpers, retry policy, and metadata parsing.

pub(crate) mod archive;
mod metadata;
mod retry;

use std::fmt::Write as _;

pub(crate) use metadata::parse_default_branch;
pub use retry::RemoteApiError;
pub(crate) use retry::{
    Auth, RateLimitHeaders, RequestOutcome, api_error, next_retry_delay, retry_warning,
};

use zeroize::Zeroizing;

use crate::core::path::Subpath;
use crate::core::source::{GitlabNamespace, RemoteProvider, RemoteSource, RepoName, RepoOwner};

const GITHUB_TOKEN_ENV_VARS: [&str; 2] = ["GITHUB_TOKEN", "GH_TOKEN"];
const GITLAB_TOKEN_ENV_VARS: [&str; 2] = ["GITLAB_TOKEN", "GL_TOKEN"];
const CODEBERG_TOKEN_ENV_VARS: [&str; 1] = ["CODEBERG_TOKEN"];

const GITHUB_API_BASE_URL: &str = "https://api.github.com";
const GITHUB_API_VERSION: &str = "2022-11-28";
const GITLAB_API_BASE_URL: &str = "https://gitlab.com/api/v4";
const CODEBERG_API_BASE_URL: &str = "https://codeberg.org/api/v1";

struct ProviderProtocol {
    token_env_vars: &'static [&'static str],
    api_base_url: &'static str,
    api_headers: &'static [(&'static str, &'static str)],
}

const GITHUB_PROTOCOL: ProviderProtocol = ProviderProtocol {
    token_env_vars: &GITHUB_TOKEN_ENV_VARS,
    api_base_url: GITHUB_API_BASE_URL,
    api_headers: &[("X-Github-Api-Version", GITHUB_API_VERSION)],
};

const GITLAB_PROTOCOL: ProviderProtocol = ProviderProtocol {
    token_env_vars: &GITLAB_TOKEN_ENV_VARS,
    api_base_url: GITLAB_API_BASE_URL,
    api_headers: &[],
};

const CODEBERG_PROTOCOL: ProviderProtocol = ProviderProtocol {
    token_env_vars: &CODEBERG_TOKEN_ENV_VARS,
    api_base_url: CODEBERG_API_BASE_URL,
    api_headers: &[],
};

const fn protocol(provider: RemoteProvider) -> &'static ProviderProtocol {
    match provider {
        RemoteProvider::Github => &GITHUB_PROTOCOL,
        RemoteProvider::Gitlab => &GITLAB_PROTOCOL,
        RemoteProvider::Codeberg => &CODEBERG_PROTOCOL,
    }
}

/// Environment variable names searched for a token, in priority order.
#[must_use]
pub(crate) const fn token_env_vars(provider: RemoteProvider) -> &'static [&'static str] {
    protocol(provider).token_env_vars
}

/// Default API base URL for `provider`.
#[must_use]
pub(crate) const fn api_base_url(provider: RemoteProvider) -> &'static str {
    protocol(provider).api_base_url
}

/// Deferred Codeberg fetch step carrying the metadata endpoint and coordinates needed to build
/// the tarball URL once the default branch is resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DefaultBranchPlan<'a> {
    pub(crate) metadata_url: String,
    api_base: &'a str,
    owner: &'a RepoOwner,
    repo: &'a RepoName,
}

impl DefaultBranchPlan<'_> {
    /// Builds the Codeberg tarball download URL for the resolved default `branch`.
    #[must_use]
    pub(crate) fn archive_url(&self, branch: &str) -> String {
        codeberg_archive_url(self.api_base, self.owner, self.repo, branch)
    }
}

/// First HTTP step required to fetch a remote repository tarball.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ArchivePlan<'a> {
    /// Tarball can be streamed directly from `url`.
    Direct { url: String },
    /// Default branch must be resolved via `metadata_url` before building the tarball URL.
    FetchDefaultBranch(DefaultBranchPlan<'a>),
}

/// Determines the initial fetch step for `source` and optional `subpath`.
#[must_use]
pub(crate) fn archive_plan<'a>(
    source: &'a RemoteSource,
    api_base: &'a str,
    subpath: Option<&Subpath>,
) -> ArchivePlan<'a> {
    let reference = source.reference();
    match source {
        RemoteSource::Github { owner, repo, .. } => ArchivePlan::Direct {
            url: github_archive_url(api_base, owner, repo, reference),
        },
        RemoteSource::Gitlab {
            namespace, repo, ..
        } => ArchivePlan::Direct {
            url: gitlab_archive_url(api_base, namespace, repo, reference, subpath),
        },
        RemoteSource::Codeberg { owner, repo, .. } => reference.map_or_else(
            || {
                ArchivePlan::FetchDefaultBranch(DefaultBranchPlan {
                    metadata_url: repo_metadata_url(api_base, owner, repo),
                    api_base,
                    owner,
                    repo,
                })
            },
            |reference| ArchivePlan::Direct {
                url: codeberg_archive_url(api_base, owner, repo, reference),
            },
        ),
    }
}

enum RequestPolicyInner {
    /// Request targets the active provider's trusted API origin.
    Api {
        provider: RemoteProvider,
        token: Option<Zeroizing<String>>,
    },
    /// Request targets an external or untrusted origin; no provider headers or tokens are sent.
    External,
}

/// Origin-bound request policy pairing `Auth` with the headers permitted for that origin (I-06).
pub(crate) struct RequestPolicy(RequestPolicyInner);

impl RequestPolicy {
    /// Builds an origin-bound policy from an already-resolved token. The token is attached only
    /// for the trusted API origin; the shell resolves it there via [`resolve_token_with`], never
    /// inside the core.
    #[must_use]
    pub(crate) fn new(
        provider: RemoteProvider,
        url: &str,
        token: Option<Zeroizing<String>>,
    ) -> Self {
        if is_api_url(provider, url) {
            Self(RequestPolicyInner::Api { provider, token })
        } else {
            Self(RequestPolicyInner::External)
        }
    }

    /// Authentication state derived from this policy.
    #[must_use]
    pub(crate) const fn auth(&self) -> Auth {
        match self.0 {
            RequestPolicyInner::Api { token: Some(_), .. } => Auth::Token,
            RequestPolicyInner::Api { token: None, .. } | RequestPolicyInner::External => {
                Auth::Anonymous
            }
        }
    }

    /// Headers permitted for this request origin.
    pub(crate) fn headers(&self) -> impl Iterator<Item = (&str, &str)> {
        let (provider_headers, auth_header) = match &self.0 {
            RequestPolicyInner::Api { provider, token } => (
                protocol(*provider).api_headers,
                token
                    .as_deref()
                    .map(|value| ("Authorization", value.as_str())),
            ),
            RequestPolicyInner::External => (&[][..], None),
        };
        provider_headers.iter().copied().chain(auth_header)
    }
}

/// Resolves the first non-blank bearer token from `env_vars` using `lookup`.
pub(crate) fn resolve_token_with<F>(env_vars: &[&str], mut lookup: F) -> Option<Zeroizing<String>>
where
    F: FnMut(&str) -> Option<String>,
{
    env_vars.iter().find_map(|key| {
        let raw = Zeroizing::new(lookup(key)?);
        format_bearer_token(&raw)
    })
}

/// Repository metadata API URL (`GET /repos/{owner}/{repo}`), used for GitHub and Codeberg.
#[must_use]
fn repo_metadata_url(base: &str, owner: &RepoOwner, repo: &RepoName) -> String {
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
    owner: &RepoOwner,
    repo: &RepoName,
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
    repo: &RepoName,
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
fn codeberg_archive_url(base: &str, owner: &RepoOwner, repo: &RepoName, reference: &str) -> String {
    let mut url = repo_metadata_url(base, owner, repo);
    url.push_str("/archive/");
    push_percent_encoded(&mut url, reference);
    url.push_str(".tar.gz");
    url
}

/// Returns `true` when `url` targets the trusted API origin for `provider`.
#[must_use]
pub(crate) fn is_api_url(provider: RemoteProvider, url: &str) -> bool {
    let base = api_base_url(provider);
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
        let name = |s: &str| RepoName::new(s).unwrap();
        let owner = |s: &str| RepoOwner::new(s).unwrap();
        let ns = |s: &str| GitlabNamespace::new(s).unwrap();

        assert_eq!(
            RemoteSource::Github {
                owner: owner("but212"),
                repo: name("codefeed"),
                reference: None,
            }
            .repo_url(),
            "https://github.com/but212/codefeed"
        );
        assert_eq!(
            RemoteSource::Gitlab {
                namespace: ns("group/sub"),
                repo: name("repo"),
                reference: None,
            }
            .repo_url(),
            "https://gitlab.com/group/sub/repo"
        );
        assert_eq!(
            RemoteSource::Codeberg {
                owner: owner("forge"),
                repo: name("repo"),
                reference: None,
            }
            .repo_url(),
            "https://codeberg.org/forge/repo"
        );
        assert_eq!(
            repo_metadata_url(
                api_base_url(RemoteProvider::Codeberg),
                &owner("forge"),
                &name("repo"),
            ),
            "https://codeberg.org/api/v1/repos/forge/repo"
        );
        assert_eq!(
            codeberg_archive_url(
                api_base_url(RemoteProvider::Codeberg),
                &owner("forge"),
                &name("repo"),
                "feature/1",
            ),
            "https://codeberg.org/api/v1/repos/forge/repo/archive/feature%2F1.tar.gz"
        );
        assert_eq!(
            github_archive_url(
                api_base_url(RemoteProvider::Github),
                &owner("rust-lang"),
                &name("cargo"),
                None,
            ),
            "https://api.github.com/repos/rust-lang/cargo/tarball"
        );
        assert_eq!(
            github_archive_url(
                api_base_url(RemoteProvider::Github),
                &owner("rust-lang"),
                &name("cargo"),
                Some("main"),
            ),
            "https://api.github.com/repos/rust-lang/cargo/tarball/main"
        );
        assert_eq!(
            github_archive_url(
                api_base_url(RemoteProvider::Github),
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
                api_base_url(RemoteProvider::Gitlab),
                &ns("group/sub"),
                &name("repo"),
                None,
                None,
            ),
            "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/repository/archive.tar.gz"
        );
        assert_eq!(
            gitlab_archive_url(
                api_base_url(RemoteProvider::Gitlab),
                &ns("group/sub"),
                &name("repo"),
                Some("feature/1"),
                None,
            ),
            "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/repository/archive.tar.gz?sha=feature%2F1"
        );
        assert_eq!(
            gitlab_archive_url(
                api_base_url(RemoteProvider::Gitlab),
                &ns("group/sub"),
                &name("repo"),
                None,
                Some(&Subpath::new("crates/core").unwrap()),
            ),
            "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/repository/archive.tar.gz?path=crates%2Fcore"
        );
        assert_eq!(
            gitlab_archive_url(
                api_base_url(RemoteProvider::Gitlab),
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
        let name = |s: &str| RepoName::new(s).unwrap();
        let owner = |s: &str| RepoOwner::new(s).unwrap();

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
                    api_base_url(RemoteProvider::Github),
                    &o,
                    &r,
                    Some(&c.to_string()),
                ),
                format!("{PREFIX}{expected}"),
                "{c:?}"
            );
        }
        assert_eq!(
            github_archive_url(api_base_url(RemoteProvider::Github), &o, &r, Some("\u{e9}")),
            format!("{PREFIX}%C3%A9")
        );
        assert_eq!(
            github_archive_url(
                api_base_url(RemoteProvider::Github),
                &owner("caf\u{e9}"),
                &name("repo"),
                None,
            ),
            "https://api.github.com/repos/caf%C3%A9/repo/tarball"
        );
        let encoded_repo = concat!("r{", "c}");
        assert_eq!(
            github_archive_url(
                api_base_url(RemoteProvider::Github),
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

        let github_vars = token_env_vars(RemoteProvider::Github);
        let gitlab_vars = token_env_vars(RemoteProvider::Gitlab);
        let codeberg_vars = token_env_vars(RemoteProvider::Codeberg);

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
    fn request_policy_headers_for_api_and_non_api_origin() {
        const GH_API_URL: &str = "https://api.github.com/repos/foo/bar/tarball";
        const GL_API_URL: &str =
            "https://gitlab.com/api/v4/projects/group%2Frepo/repository/archive.tar.gz";
        const NON_API_URL: &str = "https://codeload.github.com/foo/bar/tar.gz";

        let auth_header = Some(Zeroizing::new("Bearer test_token".to_string()));
        let policy_with = |provider, url| RequestPolicy::new(provider, url, auth_header.clone());

        let github_non_api = policy_with(RemoteProvider::Github, NON_API_URL);
        assert_eq!(github_non_api.auth(), Auth::Anonymous);
        assert_eq!(github_non_api.headers().collect::<Vec<_>>(), vec![]);

        let github_on_gl = policy_with(RemoteProvider::Github, GL_API_URL);
        assert_eq!(github_on_gl.auth(), Auth::Anonymous);
        assert_eq!(github_on_gl.headers().collect::<Vec<_>>(), vec![]);

        let gitlab_on_gh = policy_with(RemoteProvider::Gitlab, GH_API_URL);
        assert_eq!(gitlab_on_gh.auth(), Auth::Anonymous);
        assert_eq!(gitlab_on_gh.headers().collect::<Vec<_>>(), vec![]);

        let github_api = policy_with(RemoteProvider::Github, GH_API_URL);
        assert_eq!(github_api.auth(), Auth::Token);
        assert_eq!(
            github_api.headers().collect::<Vec<_>>(),
            vec![
                ("X-Github-Api-Version", "2022-11-28"),
                ("Authorization", "Bearer test_token"),
            ]
        );

        let gitlab_api = policy_with(RemoteProvider::Gitlab, GL_API_URL);
        assert_eq!(gitlab_api.auth(), Auth::Token);
        assert_eq!(
            gitlab_api.headers().collect::<Vec<_>>(),
            vec![("Authorization", "Bearer test_token")]
        );

        let github_no_auth = RequestPolicy::new(RemoteProvider::Github, GH_API_URL, None);
        assert_eq!(github_no_auth.auth(), Auth::Anonymous);
        assert_eq!(
            github_no_auth.headers().collect::<Vec<_>>(),
            vec![("X-Github-Api-Version", "2022-11-28")]
        );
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
