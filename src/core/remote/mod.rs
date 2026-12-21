//! Remote HTTP API protocol: URL/token helpers, retry policy, and metadata parsing.

mod archive;
mod metadata;
mod retry;

use std::fmt::Write as _;
use std::time::Duration;

pub(crate) use archive::{
    ARCHIVE_PAX_GLOBAL_BYTES, MeterState, Overrun, ScopedEntryKind, TarEntry, TarEntryScope,
    classify_tar_entry, parse_pax_comment,
};
pub(crate) use metadata::parse_default_branch;
pub use retry::RemoteApiError;
#[cfg(test)]
pub(crate) use retry::{MAX_ATTEMPTS, MAX_RETRY_DELAY_MS};
use retry::{RateLimitHeaders, RequestOutcome, api_error, next_retry_delay, retry_warning};

use zeroize::Zeroizing;

use crate::core::path::Subpath;
use crate::core::source::{GitlabNamespace, RemoteHost, RemoteProvider, RemoteSource, UrlSegment};

/// Bytes of a non-success remote API response body kept for the error message.
pub(crate) const REMOTE_ERROR_BODY_BYTES: u64 = 4 * 1024;
/// Maximum bytes read from a remote repository metadata JSON response (e.g. `default_branch` lookup).
pub(crate) const REMOTE_METADATA_BODY_BYTES: u64 = 64 * 1024;

struct ProviderSpec {
    label: &'static str,
    token_env_vars: &'static [&'static str],
    api_base_url: &'static str,
    api_headers: &'static [(&'static str, &'static str)],
}

const fn provider_spec(provider: RemoteProvider) -> &'static ProviderSpec {
    match provider {
        RemoteProvider::Github => &ProviderSpec {
            label: "GitHub",
            token_env_vars: &["GITHUB_TOKEN", "GH_TOKEN"],
            api_base_url: "https://api.github.com",
            api_headers: &[("X-Github-Api-Version", "2022-11-28")],
        },
        RemoteProvider::Gitlab => &ProviderSpec {
            label: "GitLab",
            token_env_vars: &["GITLAB_TOKEN", "GL_TOKEN"],
            api_base_url: "https://gitlab.com/api/v4",
            api_headers: &[],
        },
        RemoteProvider::Codeberg => &ProviderSpec {
            label: "Codeberg",
            token_env_vars: &["CODEBERG_TOKEN"],
            api_base_url: "https://codeberg.org/api/v1",
            api_headers: &[],
        },
    }
}

/// Display name used in warnings and diagnostics.
#[must_use]
const fn provider_label(provider: RemoteProvider) -> &'static str {
    provider_spec(provider).label
}

/// Default API base URL for this provider.
#[must_use]
pub(crate) const fn provider_api_base_url(provider: RemoteProvider) -> &'static str {
    provider_spec(provider).api_base_url
}

/// Environment variable names searched for a token, in priority order.
#[must_use]
pub(crate) const fn provider_token_env_vars(provider: RemoteProvider) -> &'static [&'static str] {
    provider_spec(provider).token_env_vars
}

/// Validated Codeberg repository metadata URL awaiting default-branch resolution.
///
/// The private inner string ensures archive URL construction only extends a URL built by
/// [`FetchPlan::for_source`].
pub(crate) struct PendingCodebergUrl(String);

impl PendingCodebergUrl {
    /// Returns the repository metadata API URL to fetch `default_branch` from.
    #[must_use]
    pub(crate) fn metadata_url(&self) -> &str {
        &self.0
    }

    /// Extends the metadata URL into the Codeberg archive download URL for `reference`.
    #[must_use]
    pub(crate) fn into_archive_url(mut self, reference: &str) -> String {
        self.0.push_str("/archive/");
        push_percent_encoded(&mut self.0, reference);
        self.0.push_str(".tar.gz");
        self.0
    }
}

/// Download plan for a remote source, encoding the Codeberg default-branch resolution step in the
/// type system so archive URL construction never panics.
pub(crate) enum FetchPlan {
    /// Archive download URL is immediately known (GitHub, GitLab, or Codeberg with explicit ref).
    Archive(String),
    /// Codeberg without an explicit ref must fetch repository metadata first to resolve the
    /// default branch before constructing the archive URL.
    ResolveDefaultBranch(PendingCodebergUrl),
}

impl FetchPlan {
    /// Builds the download plan for `source` against `api_base`.
    #[must_use]
    pub(crate) fn for_source(
        source: &RemoteSource,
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
            RemoteHost::Codeberg(owner) => {
                let pending = PendingCodebergUrl(repo_metadata_url(api_base, owner, &source.repo));
                match source.reference.as_deref() {
                    Some(reference) => Self::Archive(pending.into_archive_url(reference)),
                    None => Self::ResolveDefaultBranch(pending),
                }
            }
        }
    }
}

/// Decision returned after evaluating a failed HTTP status response.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RetryDecision {
    /// Wait `delay`, emit `warning`, and retry the request.
    Retry {
        /// Backoff delay before the next attempt.
        delay: Duration,
        /// Sanitized single-line warning message for stderr.
        warning: String,
    },
    /// Do not retry; read the response body and format the API error with `retry_after`.
    Abort {
        /// Parsed server retry delay from rate-limit headers, if any.
        retry_after: Option<Duration>,
    },
}

/// Origin-bound authentication state pairing permitted headers with whether a token was sent (I-06).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RequestAuth {
    provider: RemoteProvider,
    inner: RequestAuthInner,
}

#[derive(Debug, PartialEq, Eq)]
enum RequestAuthInner {
    /// Request targets the provider's trusted API origin, optionally carrying a bearer token.
    Api { token: Option<Zeroizing<String>> },
    /// Request targets an external/untrusted origin; no provider headers or tokens are sent.
    External,
}

impl RequestAuth {
    /// Resolves origin-bound authentication for `url`, calling `lookup` only for trusted API
    /// origins (I-06) so external origins never trigger token lookup or appear authenticated.
    #[must_use]
    pub(crate) fn resolve<F>(provider: RemoteProvider, url: &str, mut lookup: F) -> Self
    where
        F: FnMut(&str) -> Option<Zeroizing<String>>,
    {
        let inner = if is_api_url(provider, url) {
            let token = provider_token_env_vars(provider)
                .iter()
                .find_map(|key| format_bearer_token(lookup(key)?.as_str()));
            RequestAuthInner::Api { token }
        } else {
            RequestAuthInner::External
        };
        Self { provider, inner }
    }

    /// Returns `true` only when a bearer token is actually attached to a trusted API request.
    #[must_use]
    const fn is_authenticated(&self) -> bool {
        matches!(self.inner, RequestAuthInner::Api { token: Some(_) })
    }

    /// Headers permitted for this request origin (I-06).
    pub(crate) fn headers(&self) -> impl Iterator<Item = (&'static str, &str)> {
        let (api_headers, token) = match &self.inner {
            RequestAuthInner::Api { token } => (
                provider_spec(self.provider).api_headers,
                token.as_deref().map(String::as_str),
            ),
            RequestAuthInner::External => (&[][..], None),
        };
        api_headers
            .iter()
            .copied()
            .chain(token.map(|value| ("Authorization", value)))
    }

    /// Evaluates a non-success HTTP status response without performing body I/O.
    #[must_use]
    pub(crate) fn decide_http_failure<'a>(
        &self,
        url: &str,
        attempt: u32,
        status: u16,
        header_lookup: impl Fn(&str) -> Option<&'a [u8]>,
        now_secs: u64,
    ) -> RetryDecision {
        let rate_limit = RateLimitHeaders::from_response(header_lookup, now_secs);
        let outcome = RequestOutcome::HttpStatus { status, rate_limit };
        if let Some(delay) = next_retry_delay(attempt, &outcome) {
            let warning = retry_warning(
                provider_label(self.provider),
                format_args!("HTTP status {status}"),
                attempt + 1,
                url,
                delay,
            );
            RetryDecision::Retry { delay, warning }
        } else {
            RetryDecision::Abort {
                retry_after: rate_limit.retry_after(),
            }
        }
    }

    /// Formats a sanitized [`RemoteApiError`] using this request's provider and auth state.
    #[must_use]
    pub(crate) fn api_error(
        &self,
        status: u16,
        body: &[u8],
        retry_after: Option<Duration>,
    ) -> RemoteApiError {
        api_error(
            provider_token_env_vars(self.provider),
            status,
            body,
            retry_after,
            self.is_authenticated(),
        )
    }

    /// Evaluates a transport error for retry, returning `(delay, warning)` when retrying.
    #[must_use]
    pub(crate) fn decide_transport_retry(
        &self,
        url: &str,
        attempt: u32,
        retryable: bool,
        detail: &str,
    ) -> Option<(Duration, String)> {
        let outcome = RequestOutcome::TransportError { retryable };
        let delay = next_retry_delay(attempt, &outcome)?;
        let warning = retry_warning(
            provider_label(self.provider),
            format_args!("transport error: {detail}"),
            attempt + 1,
            url,
            delay,
        );
        Some((delay, warning))
    }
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

/// Returns `true` when `seg` is a literal or percent-encoded parent-directory segment (`..`).
fn is_dot_dot_segment(seg: &str) -> bool {
    seg == ".."
        || seg.eq_ignore_ascii_case("%2e%2e")
        || seg.eq_ignore_ascii_case(".%2e")
        || seg.eq_ignore_ascii_case("%2e.")
}

/// Returns `true` when `path` contains a parent-directory segment split by `/`, `\`, `%2f`, or `%5c`.
fn has_traversal_segment(path: &str) -> bool {
    let bytes = path.as_bytes();
    let mut seg_start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let sep_len = match bytes[i] {
            b'/' | b'\\' => 1,
            b'%' if i + 2 < bytes.len()
                && (bytes[i + 1..i + 3].eq_ignore_ascii_case(b"2f")
                    || bytes[i + 1..i + 3].eq_ignore_ascii_case(b"5c")) =>
            {
                3
            }
            _ => 0,
        };
        if sep_len > 0 {
            if is_dot_dot_segment(&path[seg_start..i]) {
                return true;
            }
            i += sep_len;
            seg_start = i;
        } else {
            i += 1;
        }
    }
    is_dot_dot_segment(&path[seg_start..])
}

/// Returns `true` when `url` targets the trusted API origin for `provider`.
#[must_use]
fn is_api_url(provider: RemoteProvider, url: &str) -> bool {
    let base = provider_api_base_url(provider);
    url.strip_prefix(base).is_some_and(|rest| {
        if rest.is_empty() {
            return true;
        }
        if !rest.starts_with('/') {
            return false;
        }
        let path = rest.split(['?', '#']).next().unwrap_or(rest);
        !has_traversal_segment(path)
    })
}

/// Returns `true` when a `Content-Type` header value has media type `text/html`.
#[must_use]
fn is_html_content_type(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|ct| {
        let media_type = ct
            .split_once(';')
            .map_or(ct, |(media, _)| media)
            .trim_ascii();
        media_type.eq_ignore_ascii_case("text/html")
    })
}

/// Rejects unexpected `text/html` success responses with a provider-labeled message.
pub(crate) fn check_response_content_type(
    provider: RemoteProvider,
    content_type: Option<&str>,
) -> Result<(), String> {
    if is_html_content_type(content_type) {
        return Err(format!(
            "{} returned an HTML page instead of expected content (authentication may be required)",
            provider_label(provider)
        ));
    }
    Ok(())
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
            ("https://api.github.com/repos/owner/repo/..%5Cother", false),
            ("https://api.github.com/repos/owner/repo/..\\other", false),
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
            (
                "https://gitlab.com/api/v4/../../group/repo/-/raw/main/file",
                false,
            ),
            ("https://gitlab.com/api/v4/%2e%2e/%2E%2E/group/repo", false),
            ("https://gitlab.com/api/v4/.%2e/group/repo", false),
            ("https://gitlab.com/api/v4/%2e./group/repo", false),
            ("https://gitlab.com/api/v4/..%2Fgroup%2Frepo", false),
            ("https://gitlab.com/api/v4/%2e%2e%2fgroup%2Frepo", false),
            (
                "https://gitlab.com/api/v4/projects/a%2Fb/repository/archive.tar.gz?path=..%2Fx",
                true,
            ),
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
            ("https://codeberg.org/api/v1/../owner/repo", false),
            ("https://codeberg.org/api/v1/%2e%2e/owner/repo", false),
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

    fn gh_archive_url(owner: &str, repo: &str, reference: Option<&str>) -> String {
        github_archive_url(
            provider_api_base_url(RemoteProvider::Github),
            &UrlSegment::repo_owner(owner).unwrap(),
            &UrlSegment::repo_name(repo).unwrap(),
            reference,
        )
    }

    #[test]
    #[allow(clippy::too_many_lines)]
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
                provider_api_base_url(RemoteProvider::Codeberg),
                &owner("forge"),
                &name("repo"),
            ),
            "https://codeberg.org/api/v1/repos/forge/repo"
        );
        assert_eq!(
            PendingCodebergUrl(repo_metadata_url(
                provider_api_base_url(RemoteProvider::Codeberg),
                &owner("forge"),
                &name("repo"),
            ))
            .into_archive_url("feature/1"),
            "https://codeberg.org/api/v1/repos/forge/repo/archive/feature%2F1.tar.gz"
        );
        assert_eq!(
            gh_archive_url("rust-lang", "cargo", None),
            "https://api.github.com/repos/rust-lang/cargo/tarball"
        );
        assert_eq!(
            gh_archive_url("rust-lang", "cargo", Some("main")),
            "https://api.github.com/repos/rust-lang/cargo/tarball/main"
        );
        assert_eq!(
            gh_archive_url("owner", "repo", Some("feature/test")),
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
                provider_api_base_url(RemoteProvider::Gitlab),
                &ns("group/sub"),
                &name("repo"),
                None,
                None,
            ),
            "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/repository/archive.tar.gz"
        );
        assert_eq!(
            gitlab_archive_url(
                provider_api_base_url(RemoteProvider::Gitlab),
                &ns("group/sub"),
                &name("repo"),
                Some("feature/1"),
                None,
            ),
            "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/repository/archive.tar.gz?sha=feature%2F1"
        );
        assert_eq!(
            gitlab_archive_url(
                provider_api_base_url(RemoteProvider::Gitlab),
                &ns("group/sub"),
                &name("repo"),
                None,
                Some(&Subpath::new("crates/core").unwrap()),
            ),
            "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/repository/archive.tar.gz?path=crates%2Fcore"
        );
        assert_eq!(
            gitlab_archive_url(
                provider_api_base_url(RemoteProvider::Gitlab),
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

        for byte in 0..128u8 {
            let c = char::from(byte);
            let expected = if c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~') {
                c.to_string()
            } else {
                format!("%{byte:02X}")
            };
            assert_eq!(
                gh_archive_url("o", "r", Some(&c.to_string())),
                format!("{PREFIX}{expected}"),
                "{c:?}"
            );
        }
        assert_eq!(
            gh_archive_url("o", "r", Some("\u{e9}")),
            format!("{PREFIX}%C3%A9")
        );
        assert_eq!(
            gh_archive_url("caf\u{e9}", "repo", None),
            "https://api.github.com/repos/caf%C3%A9/repo/tarball"
        );
        let encoded_repo = concat!("r{", "c}");
        assert_eq!(
            gh_archive_url("a<b>", encoded_repo, Some("v1")),
            "https://api.github.com/repos/a%3Cb%3E/r%7Bc%7D/tarball/v1"
        );
    }

    #[test]
    fn resolves_token_with_correct_precedence_and_trimming() {
        use std::collections::HashMap;

        let resolve = |provider, map: HashMap<&'static str, &'static str>| {
            let auth = RequestAuth::resolve(provider, provider_api_base_url(provider), |key| {
                map.get(key).copied().map(|v| Zeroizing::new(v.to_owned()))
            });
            auth.headers()
                .find(|(k, _)| *k == "Authorization")
                .map(|(_, v)| Zeroizing::new(v.to_owned()))
        };

        let env = HashMap::from([("GITHUB_TOKEN", "token_a"), ("GH_TOKEN", "token_b")]);
        assert_eq!(
            resolve(RemoteProvider::Github, env),
            Some(Zeroizing::new("Bearer token_a".into()))
        );

        let env = HashMap::from([("GH_TOKEN", "token_b")]);
        assert_eq!(
            resolve(RemoteProvider::Github, env),
            Some(Zeroizing::new("Bearer token_b".into()))
        );

        let env = HashMap::from([("GITHUB_TOKEN", "   "), ("GH_TOKEN", "valid_token")]);
        assert_eq!(
            resolve(RemoteProvider::Github, env),
            Some(Zeroizing::new("Bearer valid_token".into()))
        );

        let env = HashMap::from([("GITHUB_TOKEN", "")]);
        assert_eq!(resolve(RemoteProvider::Github, env), None);

        let env = HashMap::new();
        assert_eq!(resolve(RemoteProvider::Github, env), None);

        let gitlab_env = HashMap::from([("GITLAB_TOKEN", "gitlab_a"), ("GL_TOKEN", "gitlab_b")]);
        assert_eq!(
            resolve(RemoteProvider::Gitlab, gitlab_env),
            Some(Zeroizing::new("Bearer gitlab_a".into()))
        );
        let gitlab_fallback = HashMap::from([("GL_TOKEN", "gitlab_b")]);
        assert_eq!(
            resolve(RemoteProvider::Gitlab, gitlab_fallback),
            Some(Zeroizing::new("Bearer gitlab_b".into()))
        );

        let cb_env = HashMap::from([("CODEBERG_TOKEN", "cb_tok")]);
        assert_eq!(
            resolve(RemoteProvider::Codeberg, cb_env),
            Some(Zeroizing::new("Bearer cb_tok".into()))
        );
    }

    #[test]
    fn request_auth_attaches_headers_and_auth_flag_only_for_api_origins() {
        type Case<'a> = (
            RemoteProvider,
            &'a str,
            Option<&'a str>,
            bool,
            &'a [(&'a str, &'a str)],
        );
        let token = Some("test_token");
        let cases: [Case<'_>; 6] = [
            (
                RemoteProvider::Github,
                "https://example.com/archive",
                token,
                false,
                &[],
            ),
            (
                RemoteProvider::Gitlab,
                "https://gitlab.com/api/v4/../../group/repo",
                token,
                false,
                &[],
            ),
            (
                RemoteProvider::Github,
                "https://api.github.com/repos/o/r",
                None,
                false,
                &[("X-Github-Api-Version", "2022-11-28")],
            ),
            (
                RemoteProvider::Github,
                "https://api.github.com/repos/o/r",
                token,
                true,
                &[
                    ("X-Github-Api-Version", "2022-11-28"),
                    ("Authorization", "Bearer test_token"),
                ],
            ),
            (
                RemoteProvider::Gitlab,
                "https://gitlab.com/api/v4/projects/a%2Fb/repository/archive.tar.gz",
                token,
                true,
                &[("Authorization", "Bearer test_token")],
            ),
            (
                RemoteProvider::Gitlab,
                "https://gitlab.com/api/v4/projects/a%2Fb/repository/archive.tar.gz",
                None,
                false,
                &[],
            ),
        ];

        for (provider, url, tok, expected_authed, expected_headers) in cases {
            let auth = RequestAuth::resolve(provider, url, |_| {
                assert!(
                    expected_authed || tok.is_none(),
                    "lookup must not be called for external origin: {url}"
                );
                tok.map(|v| Zeroizing::new(v.to_owned()))
            });
            assert_eq!(auth.is_authenticated(), expected_authed, "{url}");
            assert_eq!(
                auth.headers().collect::<Vec<_>>(),
                expected_headers,
                "{url}"
            );
        }
    }

    #[test]
    fn classifies_html_content_type() {
        assert!(is_html_content_type(Some("text/html")));
        assert!(is_html_content_type(Some("TEXT/HTML")));
        assert!(is_html_content_type(Some("text/html; charset=utf-8")));
        assert!(is_html_content_type(Some(" text/html ")));
        assert!(is_html_content_type(Some("\t text/html \t")));
        // Only ASCII whitespace (OWS) is trimmed from the media type; non-ASCII whitespace
        // prefixes do not make a non-HTML response look like HTML.
        assert!(!is_html_content_type(Some("\u{00A0}text/html")));
        assert!(!is_html_content_type(Some("application/json")));
        assert!(!is_html_content_type(Some("text/plain")));
        assert!(!is_html_content_type(None));
    }

    #[test]
    fn request_auth_decisions_and_content_type_check_match_contract() {
        let external = RequestAuth::resolve(
            RemoteProvider::Github,
            "https://codeload.github.com/o/r/tar.gz/main",
            |_| panic!("external origin must not look up tokens"),
        );
        let retry = external.decide_http_failure(
            "https://codeload.github.com/o/r/tar.gz/main",
            0,
            503,
            |_| None,
            0,
        );
        assert!(matches!(
            retry,
            RetryDecision::Retry { warning, .. } if warning.contains("GitHub") && warning.contains("503")
        ));

        let abort = external.decide_http_failure(
            "https://codeload.github.com/o/r/tar.gz/main",
            0,
            403,
            |name| (name == "retry-after").then_some(&b"9999"[..]),
            0,
        );
        assert_eq!(
            abort,
            RetryDecision::Abort {
                retry_after: Some(Duration::from_secs(9999))
            }
        );

        let err = external.api_error(403, b"forbidden", Some(Duration::from_secs(12)));
        assert!(err.to_string().contains("GITHUB_TOKEN or GH_TOKEN"));
        assert!(
            external
                .decide_transport_retry("https://codeload.github.com/", 0, true, "reset")
                .is_some()
        );
        assert_eq!(
            external.decide_transport_retry("https://codeload.github.com/", 0, false, "bad url"),
            None
        );

        assert!(
            check_response_content_type(RemoteProvider::Gitlab, Some("application/gzip")).is_ok()
        );
        assert!(
            check_response_content_type(RemoteProvider::Gitlab, Some("text/html; charset=utf-8"))
                .unwrap_err()
                .contains("GitLab")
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
