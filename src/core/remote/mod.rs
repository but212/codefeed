//! Remote HTTP API protocol: provider registry, URL/token helpers, retry policy, and metadata parsing.

mod metadata;
mod retry;

use std::fmt::Write as _;

pub(crate) use metadata::parse_default_branch;
pub use retry::RemoteApiError;
pub(crate) use retry::{
    Auth, RateLimitHeaders, RequestOutcome, api_error, next_retry_delay, retry_warning,
};

use zeroize::Zeroizing;

use crate::core::source::{GitlabNamespace, RepoName, RepoOwner, Subpath};

const GITHUB_TOKEN_ENV_VARS: [&str; 2] = ["GITHUB_TOKEN", "GH_TOKEN"];
const GITLAB_TOKEN_ENV_VARS: [&str; 2] = ["GITLAB_TOKEN", "GL_TOKEN"];
const CODEBERG_TOKEN_ENV_VARS: [&str; 1] = ["CODEBERG_TOKEN"];

const GITHUB_API_BASE_URL: &str = "https://api.github.com";
const GITHUB_API_VERSION: &str = "2022-11-28";
const GITLAB_API_BASE_URL: &str = "https://gitlab.com/api/v4";
const CODEBERG_API_BASE_URL: &str = "https://codeberg.org/api/v1";

/// Remote hosting provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteProvider {
    Github,
    Gitlab,
    Codeberg,
}

impl RemoteProvider {
    /// Display name used in warnings and diagnostics.
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Github => "GitHub",
            Self::Gitlab => "GitLab",
            Self::Codeberg => "Codeberg",
        }
    }

    /// Environment variable names searched for a token, in priority order.
    #[must_use]
    pub(crate) const fn token_env_vars(self) -> &'static [&'static str] {
        match self {
            Self::Github => &GITHUB_TOKEN_ENV_VARS,
            Self::Gitlab => &GITLAB_TOKEN_ENV_VARS,
            Self::Codeberg => &CODEBERG_TOKEN_ENV_VARS,
        }
    }

    /// Default API base URL for this provider.
    #[must_use]
    pub(crate) const fn api_base_url(self) -> &'static str {
        match self {
            Self::Github => GITHUB_API_BASE_URL,
            Self::Gitlab => GITLAB_API_BASE_URL,
            Self::Codeberg => CODEBERG_API_BASE_URL,
        }
    }

    /// Provider-specific HTTP headers sent to the trusted API origin.
    #[must_use]
    pub(crate) const fn api_headers(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Github => &[("X-Github-Api-Version", GITHUB_API_VERSION)],
            Self::Gitlab | Self::Codeberg => &[],
        }
    }
    /// Default public web host for this provider.
    #[must_use]
    pub(crate) const fn web_host(self) -> &'static str {
        match self {
            Self::Github => "github.com",
            Self::Gitlab => "gitlab.com",
            Self::Codeberg => "codeberg.org",
        }
    }

    /// Resolves a host name (case-insensitively) to its supported [`RemoteProvider`].
    #[must_use]
    pub(crate) fn from_web_host(host: &str) -> Option<Self> {
        [Self::Github, Self::Gitlab, Self::Codeberg]
            .into_iter()
            .find(|provider| host.eq_ignore_ascii_case(provider.web_host()))
    }
}

/// Borrowed target repository coordinates enforcing provider-specific identifier types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteTarget<'a> {
    Github {
        owner: &'a RepoOwner,
        repo: &'a RepoName,
    },
    Gitlab {
        namespace: &'a GitlabNamespace,
        repo: &'a RepoName,
    },
    Codeberg {
        owner: &'a RepoOwner,
        repo: &'a RepoName,
    },
}

impl RemoteTarget<'_> {
    /// Hosting provider corresponding to this target.
    #[must_use]
    pub(crate) const fn provider(self) -> RemoteProvider {
        match self {
            Self::Github { .. } => RemoteProvider::Github,
            Self::Gitlab { .. } => RemoteProvider::Gitlab,
            Self::Codeberg { .. } => RemoteProvider::Codeberg,
        }
    }
}

/// Returns `true` when a `Content-Type` header value has media type `text/html`.
#[must_use]
pub(crate) fn is_html_content_type(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|ct| {
        let media_type = ct.split(';').next().unwrap_or(ct).trim();
        media_type.eq_ignore_ascii_case("text/html")
    })
}

/// Returns `true` when `url` targets the trusted API origin for `provider`.
#[must_use]
pub(crate) fn is_api_url(provider: RemoteProvider, url: &str) -> bool {
    let base = provider.api_base_url();
    url.strip_prefix(base)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Normalizes a raw token string into a `Bearer <token>` header value, returning `None` if blank.
#[must_use]
pub(crate) fn format_bearer_token(raw: &str) -> Option<Zeroizing<String>> {
    let trimmed = raw.trim_ascii();
    (!trimmed.is_empty()).then(|| Zeroizing::new(format!("Bearer {trimmed}")))
}

/// Canonical public web URL for a repository, used as the digest label for remote sources.
#[must_use]
pub(crate) fn repository_url(target: RemoteTarget<'_>) -> String {
    let (owner, repo): (&str, &RepoName) = match target {
        RemoteTarget::Github { owner, repo } | RemoteTarget::Codeberg { owner, repo } => {
            (owner, repo)
        }
        RemoteTarget::Gitlab { namespace, repo } => (namespace, repo),
    };
    format!("https://{}/{owner}/{repo}", target.provider().web_host())
}

/// Repository metadata API URL for Codeberg (`GET /repos/{owner}/{repo}`).
#[must_use]
pub(crate) fn repo_metadata_url(base: &str, owner: &RepoOwner, repo: &RepoName) -> String {
    let mut url = format!("{base}/repos/");
    push_percent_encoded(&mut url, owner);
    url.push('/');
    push_percent_encoded(&mut url, repo);
    url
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

/// Constructs the GitHub tarball download URL under `base`.
#[must_use]
pub(crate) fn github_tarball_url(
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
pub(crate) fn gitlab_tarball_url(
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
pub(crate) fn codeberg_tarball_url(
    base: &str,
    owner: &RepoOwner,
    repo: &RepoName,
    reference: &str,
) -> String {
    let mut url = repo_metadata_url(base, owner, repo);
    url.push_str("/archive/");
    push_percent_encoded(&mut url, reference);
    url.push_str(".tar.gz");
    url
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
            repository_url(RemoteTarget::Github {
                owner: &owner("but212"),
                repo: &name("codefeed"),
            }),
            "https://github.com/but212/codefeed"
        );
        assert_eq!(
            repository_url(RemoteTarget::Gitlab {
                namespace: &ns("group/sub"),
                repo: &name("repo"),
            }),
            "https://gitlab.com/group/sub/repo"
        );
        assert_eq!(
            repository_url(RemoteTarget::Codeberg {
                owner: &owner("forge"),
                repo: &name("repo"),
            }),
            "https://codeberg.org/forge/repo"
        );
        assert_eq!(
            repo_metadata_url(CODEBERG_API_BASE_URL, &owner("forge"), &name("repo")),
            "https://codeberg.org/api/v1/repos/forge/repo"
        );
        assert_eq!(
            codeberg_tarball_url(
                CODEBERG_API_BASE_URL,
                &owner("forge"),
                &name("repo"),
                "feature/1"
            ),
            "https://codeberg.org/api/v1/repos/forge/repo/archive/feature%2F1.tar.gz"
        );
        assert_eq!(
            github_tarball_url(
                GITHUB_API_BASE_URL,
                &owner("rust-lang"),
                &name("cargo"),
                None
            ),
            "https://api.github.com/repos/rust-lang/cargo/tarball"
        );
        assert_eq!(
            github_tarball_url(
                GITHUB_API_BASE_URL,
                &owner("rust-lang"),
                &name("cargo"),
                Some("main")
            ),
            "https://api.github.com/repos/rust-lang/cargo/tarball/main"
        );
        assert_eq!(
            github_tarball_url(
                GITHUB_API_BASE_URL,
                &owner("owner"),
                &name("repo"),
                Some("feature/test")
            ),
            "https://api.github.com/repos/owner/repo/tarball/feature%2Ftest"
        );
        assert_eq!(
            github_tarball_url(
                "http://127.0.0.1:8080",
                &owner("owner"),
                &name("repo"),
                Some("main")
            ),
            "http://127.0.0.1:8080/repos/owner/repo/tarball/main"
        );
        assert_eq!(
            gitlab_tarball_url(
                GITLAB_API_BASE_URL,
                &ns("group/sub"),
                &name("repo"),
                None,
                None
            ),
            "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/repository/archive.tar.gz"
        );
        assert_eq!(
            gitlab_tarball_url(
                GITLAB_API_BASE_URL,
                &ns("group/sub"),
                &name("repo"),
                Some("feature/1"),
                None
            ),
            "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/repository/archive.tar.gz?sha=feature%2F1"
        );
        assert_eq!(
            gitlab_tarball_url(
                GITLAB_API_BASE_URL,
                &ns("group/sub"),
                &name("repo"),
                None,
                Some(&Subpath::new("crates/core").unwrap()),
            ),
            "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/repository/archive.tar.gz?path=crates%2Fcore"
        );
        assert_eq!(
            gitlab_tarball_url(
                GITLAB_API_BASE_URL,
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
                github_tarball_url(GITHUB_API_BASE_URL, &o, &r, Some(&c.to_string())),
                format!("{PREFIX}{expected}"),
                "{c:?}"
            );
        }
        assert_eq!(
            github_tarball_url(GITHUB_API_BASE_URL, &o, &r, Some("\u{e9}")),
            format!("{PREFIX}%C3%A9")
        );
        assert_eq!(
            github_tarball_url(
                GITHUB_API_BASE_URL,
                &owner("caf\u{e9}"),
                &name("repo"),
                None
            ),
            "https://api.github.com/repos/caf%C3%A9/repo/tarball"
        );
        let encoded_repo = concat!("r{", "c}");
        assert_eq!(
            github_tarball_url(
                GITHUB_API_BASE_URL,
                &owner("a<b>"),
                &name(encoded_repo),
                Some("v1")
            ),
            "https://api.github.com/repos/a%3Cb%3E/r%7Bc%7D/tarball/v1"
        );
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
