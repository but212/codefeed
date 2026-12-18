//! Remote HTTP API protocol: URL/token helpers, retry policy, and API error types.

use std::fmt::{Display, Formatter, Result, Write as _};
use std::num::IntErrorKind;
use std::time::{Duration, UNIX_EPOCH};

use httpdate::parse_http_date;
use zeroize::Zeroizing;

use crate::core::error::sanitize_single_line;
use crate::core::policy::{MAX_ATTEMPTS, RETRY_INITIAL_DELAY_MS, RETRY_MAX_DELAY_MS};
use crate::core::source::{GithubOwner, GitlabNamespace, RepoName, Subpath};

/// Environment variables holding the GitHub token, in lookup order. The first non-empty value wins.
pub(crate) const GITHUB_TOKEN_ENV_VARS: [&str; 2] = ["GITHUB_TOKEN", "GH_TOKEN"];
/// Environment variables holding the GitLab token, in lookup order. The first non-empty value wins.
pub(crate) const GITLAB_TOKEN_ENV_VARS: [&str; 2] = ["GITLAB_TOKEN", "GL_TOKEN"];

const GITHUB_API_BASE_URL: &str = "https://api.github.com";
const GITHUB_API_VERSION: &str = "2022-11-28";
const GITLAB_API_BASE_URL: &str = "https://gitlab.com/api/v4";

/// Remote hosting provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteProvider {
    Github,
    Gitlab,
}

impl RemoteProvider {
    /// Display name used in warnings and diagnostics.
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Github => "GitHub",
            Self::Gitlab => "GitLab",
        }
    }

    /// Environment variable names searched for a token, in priority order.
    #[must_use]
    pub(crate) const fn token_env_vars(self) -> [&'static str; 2] {
        match self {
            Self::Github => GITHUB_TOKEN_ENV_VARS,
            Self::Gitlab => GITLAB_TOKEN_ENV_VARS,
        }
    }

    /// Default API base URL for this provider.
    #[must_use]
    pub(crate) const fn api_base_url(self) -> &'static str {
        match self {
            Self::Github => GITHUB_API_BASE_URL,
            Self::Gitlab => GITLAB_API_BASE_URL,
        }
    }

    /// Provider-specific HTTP headers sent to the trusted API origin.
    #[must_use]
    pub(crate) const fn api_headers(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Github => &[("X-Github-Api-Version", GITHUB_API_VERSION)],
            Self::Gitlab => &[],
        }
    }
}

/// Borrowed target repository coordinates for URL construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteTarget<'a> {
    Github {
        owner: &'a GithubOwner,
        repo: &'a RepoName,
    },
    Gitlab {
        namespace: &'a GitlabNamespace,
        repo: &'a RepoName,
    },
}

impl RemoteTarget<'_> {
    #[must_use]
    pub(crate) const fn provider(self) -> RemoteProvider {
        match self {
            Self::Github { .. } => RemoteProvider::Github,
            Self::Gitlab { .. } => RemoteProvider::Gitlab,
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
    match target {
        RemoteTarget::Github { owner, repo } => format!("https://github.com/{owner}/{repo}"),
        RemoteTarget::Gitlab { namespace, repo } => {
            format!("https://gitlab.com/{namespace}/{repo}")
        }
    }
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

/// Constructs the tarball download URL under `base` for the given repository, optional Git reference, and optional subpath.
#[must_use]
pub(crate) fn tarball_url(
    base: &str,
    target: RemoteTarget<'_>,
    reference: Option<&str>,
    subpath: Option<&Subpath>,
) -> String {
    match target {
        RemoteTarget::Github { owner, repo } => {
            let mut url = format!("{base}/repos/");
            push_percent_encoded(&mut url, owner);
            url.push('/');
            push_percent_encoded(&mut url, repo);
            url.push_str("/tarball");

            if let Some(reference) = reference {
                url.push('/');
                push_percent_encoded(&mut url, reference);
            }
            url
        }
        RemoteTarget::Gitlab { namespace, repo } => {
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
    }
}

/// Non-success remote API response. `Display` renders the message without the error-kind prefix.
///
/// All fields are private: the message is built once from the status and retry delay, so
/// callers read them through accessors and cannot make them disagree with the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteApiError {
    status: u16,
    retry_after: Option<Duration>,
    message: String,
}

impl RemoteApiError {
    /// HTTP status code of the response.
    #[must_use]
    pub const fn status(&self) -> u16 {
        self.status
    }

    /// Delay the server requested before a retry, when it gave one.
    #[must_use]
    pub const fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }
}

impl Display for RemoteApiError {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RemoteApiError {}

/// Whether the remote API request carried a token. A redirect target never receives it
/// (`RedirectAuthHeaders::Never`), so an error from one is classified by the API request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Auth {
    /// No token was sent.
    Anonymous,
    /// A token was sent to the provider's API origin.
    Token,
}

/// Error for a non-success response. The message names `status`, so the code is the only source.
/// The token hint appears only for an anonymous 403 or 429: a token that was sent is not the fix.
#[must_use]
pub(crate) fn api_error(
    provider: RemoteProvider,
    status: u16,
    body: &[u8],
    retry_after: Option<Duration>,
    auth: Auth,
) -> RemoteApiError {
    let detail = sanitize_single_line(String::from_utf8_lossy(body));
    let mut message = format!("HTTP {status}: {detail}");
    if let Some(d) = retry_after {
        let _ = write!(message, " (retry available in {}s)", d.as_secs());
    }
    if auth == Auth::Anonymous && matches!(status, 429 | 403) {
        let vars = provider.token_env_vars().join(" or ");
        let _ = write!(
            message,
            " (set {vars} to authenticate or increase rate limits)"
        );
    }

    RemoteApiError {
        status,
        retry_after,
        message,
    }
}

/// Warning printed before retrying a transient remote failure.
#[must_use]
pub(crate) fn retry_warning(
    provider: RemoteProvider,
    reason: impl Display,
    attempt: u32,
    url: &str,
    delay: Duration,
) -> String {
    let reason = sanitize_single_line(reason.to_string());
    let label = provider.label();
    format!(
        "warning: {label} {reason} on attempt {attempt}/{MAX_ATTEMPTS} for {url}; retrying in {delay:?}"
    )
}

/// Returns `true` if HTTP status code is transient/retryable (HTTP 429, 5xx, or rate-limited 403).
#[must_use]
const fn is_retryable_http_status(status_code: u16, is_rate_limit: bool) -> bool {
    matches!(status_code, 429 | 500..=599) || (status_code == 403 && is_rate_limit)
}

/// Calculates bounded exponential backoff duration for `attempt`.
#[must_use]
const fn retry_delay(attempt: u32) -> Duration {
    let shift = if attempt < 16 { attempt } else { 16 };
    let multiplier = 1_u64 << shift;
    let exp = RETRY_INITIAL_DELAY_MS.saturating_mul(multiplier);
    Duration::from_millis(if exp < RETRY_MAX_DELAY_MS {
        exp
    } else {
        RETRY_MAX_DELAY_MS
    })
}

const _: () = assert!(
    MAX_ATTEMPTS >= 1
        && RETRY_INITIAL_DELAY_MS > 0
        && RETRY_INITIAL_DELAY_MS <= RETRY_MAX_DELAY_MS
        && retry_delay(0).as_millis() == RETRY_INITIAL_DELAY_MS as u128
        && retry_delay(u32::MAX).as_millis() == RETRY_MAX_DELAY_MS as u128
);

/// Rate-limit facts from one response's headers. The shell reads the raw values; this type decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RateLimitHeaders {
    /// No `Retry-After` header and quota is not exhausted.
    NotLimited,
    /// `Retry-After` was present or quota was exhausted, with an optional resolved wait.
    Limited { retry_after: Option<Duration> },
}

/// Parses a trimmed decimal integer, saturating all-digit overflow to `u64::MAX`.
fn parse_saturating_u64(value: &str) -> Option<u64> {
    let trimmed = value.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match trimmed.parse::<u64>() {
        Ok(n) => Some(n),
        Err(e) if *e.kind() == IntErrorKind::PosOverflow => Some(u64::MAX),
        Err(_) => None,
    }
}

/// Resolves a Unix epoch timestamp in seconds against `now_secs`; due or past timestamps wait 0.
const fn wait_until(target_secs: u64, now_secs: u64) -> Duration {
    Duration::from_secs(target_secs.saturating_sub(now_secs))
}

impl RateLimitHeaders {
    /// Parses raw header bytes against `now_secs`, where `None` means the header was absent.
    /// A present but non-UTF-8 `Retry-After` still marks the response rate-limited with no delay.
    #[must_use]
    pub(crate) fn parse(
        retry_after: Option<&[u8]>,
        remaining: Option<&[u8]>,
        reset: Option<&[u8]>,
        now_secs: u64,
    ) -> Self {
        let retry_text = retry_after.and_then(|b| str::from_utf8(b).ok());
        let delay = retry_text
            .and_then(|v| parse_http_date(v.trim()).ok())
            .and_then(|date| date.duration_since(UNIX_EPOCH).ok())
            .map(|d| wait_until(d.as_secs(), now_secs))
            .or_else(|| {
                retry_text
                    .and_then(parse_saturating_u64)
                    .map(Duration::from_secs)
            });
        if delay.is_some() {
            return Self::Limited { retry_after: delay };
        }

        let quota_exhausted = remaining
            .and_then(|b| str::from_utf8(b).ok())
            .is_some_and(|v| v.trim() == "0");
        if quota_exhausted {
            let retry_after = reset
                .and_then(|b| str::from_utf8(b).ok())
                .and_then(parse_saturating_u64)
                .map(|secs| wait_until(secs, now_secs));
            Self::Limited { retry_after }
        } else if retry_after.is_some() {
            Self::Limited { retry_after: None }
        } else {
            Self::NotLimited
        }
    }

    /// Delay before retrying. `Retry-After` wins; otherwise the reset epoch counts only once quota is exhausted.
    #[must_use]
    pub(crate) const fn retry_after(self) -> Option<Duration> {
        match self {
            Self::Limited { retry_after } => retry_after,
            Self::NotLimited => None,
        }
    }

    /// Resolves rate-limit headers from an HTTP response header lookup, preferring `x-ratelimit-*`
    /// over GitLab's unprefixed `ratelimit-*`.
    #[must_use]
    pub(crate) fn from_response<'a>(
        lookup: impl Fn(&str) -> Option<&'a [u8]>,
        now_secs: u64,
    ) -> Self {
        Self::parse(
            lookup("retry-after"),
            lookup("x-ratelimit-remaining").or_else(|| lookup("ratelimit-remaining")),
            lookup("x-ratelimit-reset").or_else(|| lookup("ratelimit-reset")),
            now_secs,
        )
    }
}

/// Action outcome from a network / HTTP attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestOutcome {
    HttpStatus {
        status: u16,
        rate_limit: RateLimitHeaders,
    },
    TransportError {
        retryable: bool,
    },
}

/// Returns the backoff delay if `outcome` at zero-based `attempt` should be retried, or `None` to fail.
#[must_use]
pub(crate) const fn next_retry_delay(attempt: u32, outcome: &RequestOutcome) -> Option<Duration> {
    let (retryable, server_delay) = match outcome {
        RequestOutcome::HttpStatus { status, rate_limit } => (
            is_retryable_http_status(*status, !matches!(rate_limit, RateLimitHeaders::NotLimited)),
            rate_limit.retry_after(),
        ),
        RequestOutcome::TransportError { retryable } => (*retryable, None),
    };
    if (attempt as u64) >= (MAX_ATTEMPTS as u64) - 1 || !retryable {
        return None;
    }
    match server_delay {
        Some(d) if d.as_millis() > RETRY_MAX_DELAY_MS as u128 => None,
        Some(d) => Some(d),
        None => Some(retry_delay(attempt)),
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
    }

    #[test]
    fn builds_repository_and_tarball_urls() {
        fn gh<'a>(o: &'a GithubOwner, r: &'a RepoName) -> RemoteTarget<'a> {
            RemoteTarget::Github { owner: o, repo: r }
        }
        fn gl<'a>(ns: &'a GitlabNamespace, r: &'a RepoName) -> RemoteTarget<'a> {
            RemoteTarget::Gitlab {
                namespace: ns,
                repo: r,
            }
        }
        let owner = |s: &str| GithubOwner::new(s).unwrap();
        let name = |s: &str| RepoName::new(s).unwrap();
        let gl_ns = |s: &str| GitlabNamespace::new(s).unwrap();

        assert_eq!(
            repository_url(gh(&owner("but212"), &name("codefeed"))),
            "https://github.com/but212/codefeed"
        );
        assert_eq!(
            repository_url(gl(&gl_ns("group/sub"), &name("repo"))),
            "https://gitlab.com/group/sub/repo"
        );
        assert_eq!(
            tarball_url(
                GITHUB_API_BASE_URL,
                gh(&owner("rust-lang"), &name("cargo")),
                None,
                None,
            ),
            "https://api.github.com/repos/rust-lang/cargo/tarball"
        );
        assert_eq!(
            tarball_url(
                GITHUB_API_BASE_URL,
                gh(&owner("rust-lang"), &name("cargo")),
                Some("main"),
                None,
            ),
            "https://api.github.com/repos/rust-lang/cargo/tarball/main"
        );
        assert_eq!(
            tarball_url(
                GITHUB_API_BASE_URL,
                gh(&owner("owner"), &name("repo")),
                Some("feature/test"),
                None,
            ),
            "https://api.github.com/repos/owner/repo/tarball/feature%2Ftest"
        );
        assert_eq!(
            tarball_url(
                "http://127.0.0.1:8080",
                gh(&owner("owner"), &name("repo")),
                Some("main"),
                None,
            ),
            "http://127.0.0.1:8080/repos/owner/repo/tarball/main"
        );
        assert_eq!(
            tarball_url(
                GITLAB_API_BASE_URL,
                gl(&gl_ns("group/sub"), &name("repo")),
                None,
                None,
            ),
            "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/repository/archive.tar.gz"
        );
        assert_eq!(
            tarball_url(
                GITLAB_API_BASE_URL,
                gl(&gl_ns("group/sub"), &name("repo")),
                Some("feature/1"),
                None,
            ),
            "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/repository/archive.tar.gz?sha=feature%2F1"
        );
        assert_eq!(
            tarball_url(
                GITLAB_API_BASE_URL,
                gl(&gl_ns("group/sub"), &name("repo")),
                None,
                Some(&Subpath::new("crates/core").unwrap()),
            ),
            "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/repository/archive.tar.gz?path=crates%2Fcore"
        );
        assert_eq!(
            tarball_url(
                GITLAB_API_BASE_URL,
                gl(&gl_ns("group/sub"), &name("repo")),
                Some("main"),
                Some(&Subpath::new("crates/core").unwrap()),
            ),
            "https://gitlab.com/api/v4/projects/group%2Fsub%2Frepo/repository/archive.tar.gz?sha=main&path=crates%2Fcore"
        );
    }

    #[test]
    fn encodes_tarball_url_components() {
        const PREFIX: &str = "https://api.github.com/repos/o/r/tarball/";
        fn gh<'a>(o: &'a GithubOwner, r: &'a RepoName) -> RemoteTarget<'a> {
            RemoteTarget::Github { owner: o, repo: r }
        }
        let owner = |s: &str| GithubOwner::new(s).unwrap();
        let name = |s: &str| RepoName::new(s).unwrap();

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
                tarball_url(GITHUB_API_BASE_URL, gh(&o, &r), Some(&c.to_string()), None),
                format!("{PREFIX}{expected}"),
                "{c:?}"
            );
        }
        assert_eq!(
            tarball_url(GITHUB_API_BASE_URL, gh(&o, &r), Some("\u{e9}"), None),
            format!("{PREFIX}%C3%A9")
        );
        assert_eq!(
            tarball_url(
                GITHUB_API_BASE_URL,
                gh(&owner("caf\u{e9}"), &name("repo")),
                None,
                None,
            ),
            "https://api.github.com/repos/caf%C3%A9/repo/tarball"
        );
        let encoded_repo = concat!("r{", "c}");
        assert_eq!(
            tarball_url(
                GITHUB_API_BASE_URL,
                gh(&owner("a<b>"), &name(encoded_repo)),
                Some("v1"),
                None,
            ),
            "https://api.github.com/repos/a%3Cb%3E/r%7Bc%7D/tarball/v1"
        );
    }

    #[test]
    fn api_error_message_keeps_literal_contract_text() {
        const TOKEN_HINT: &str =
            "(set GITHUB_TOKEN or GH_TOKEN to authenticate or increase rate limits)";
        // Literal anchors for the oracle in `api_error_message_is_exact_for_every_http_status_code_and_auth`.
        assert_eq!(GITHUB_TOKEN_ENV_VARS, ["GITHUB_TOKEN", "GH_TOKEN"]);
        assert_eq!(GITLAB_TOKEN_ENV_VARS, ["GITLAB_TOKEN", "GL_TOKEN"]);
        let err = api_error(
            RemoteProvider::Github,
            429,
            b"rate limit",
            Some(Duration::from_secs(7)),
            Auth::Anonymous,
        );
        assert_eq!(
            err.to_string(),
            format!("HTTP 429: rate limit (retry available in 7s) {TOKEN_HINT}")
        );

        let gl_err = api_error(
            RemoteProvider::Gitlab,
            429,
            b"too many requests",
            None,
            Auth::Anonymous,
        );
        assert_eq!(
            gl_err.to_string(),
            "HTTP 429: too many requests (set GITLAB_TOKEN or GL_TOKEN to authenticate or increase rate limits)"
        );

        let err = api_error(
            RemoteProvider::Github,
            400,
            b"error\twith\nnewlines\r\nand\x1b[31mANSI\x07bell\x7fdel\x80c1",
            None,
            Auth::Anonymous,
        );
        assert_eq!(
            err.to_string(),
            "HTTP 400: error with newlines  and\u{FFFD}[31mANSI\u{FFFD}bell\u{FFFD}del\u{FFFD}c1"
        );

        for (retry, expected_secs) in [
            (Duration::ZERO, 0),
            (Duration::from_millis(999), 0),
            (Duration::from_millis(1000), 1),
        ] {
            assert_eq!(
                api_error(
                    RemoteProvider::Github,
                    404,
                    b"x",
                    Some(retry),
                    Auth::Anonymous
                )
                .to_string(),
                format!("HTTP 404: x (retry available in {expected_secs}s)"),
                "retry {retry:?}"
            );
        }
    }

    #[test]
    fn api_error_message_is_exact_for_every_http_status_code_and_auth() {
        // Exact message the contract requires. Only an anonymous 403 or 429 carries the token hint.
        let expected_message =
            |provider: RemoteProvider, status: u16, auth: Auth, detail: &str, retry: &str| {
                let token_hint = match provider {
                    RemoteProvider::Github => {
                        "(set GITHUB_TOKEN or GH_TOKEN to authenticate or increase rate limits)"
                    }
                    RemoteProvider::Gitlab => {
                        "(set GITLAB_TOKEN or GL_TOKEN to authenticate or increase rate limits)"
                    }
                };
                if auth == Auth::Anonymous && matches!(status, 403 | 429) {
                    format!("HTTP {status}: {detail}{retry} {token_hint}")
                } else {
                    format!("HTTP {status}: {detail}{retry}")
                }
            };
        for provider in [RemoteProvider::Github, RemoteProvider::Gitlab] {
            for auth in [Auth::Anonymous, Auth::Token] {
                for status in 100..=599_u16 {
                    let err = api_error(provider, status, b"x", None, auth);
                    assert_eq!(err.status(), status);
                    assert_eq!(
                        err.retry_after(),
                        None,
                        "{provider:?} status {status} {auth:?}"
                    );
                    assert_eq!(
                        err.to_string(),
                        expected_message(provider, status, auth, "x", ""),
                        "{provider:?} status {status} {auth:?}"
                    );

                    let err = api_error(
                        provider,
                        status,
                        b"x",
                        Some(Duration::from_millis(1900)),
                        auth,
                    );
                    assert_eq!(err.retry_after(), Some(Duration::from_millis(1900)));
                    assert_eq!(
                        err.to_string(),
                        expected_message(provider, status, auth, "x", " (retry available in 1s)"),
                        "{provider:?} status {status} {auth:?} with retry"
                    );
                }
            }
        }
    }

    #[test]
    fn retry_messages_match_attempt_delay_and_transport_text() {
        let url = "https://api.github.com/repos/o/r/tarball";
        assert_eq!(
            retry_warning(
                RemoteProvider::Github,
                format_args!("HTTP status {}", 503),
                1,
                url,
                Duration::from_millis(250)
            ),
            format!(
                "warning: GitHub HTTP status 503 on attempt 1/{MAX_ATTEMPTS} for {url}; retrying in 250ms"
            )
        );
        assert_eq!(
            retry_warning(
                RemoteProvider::Github,
                format_args!("transport error: {}", "connection\treset\nby peer"),
                2,
                url,
                Duration::from_secs(1)
            ),
            format!(
                "warning: GitHub transport error: connection reset by peer on attempt 2/{MAX_ATTEMPTS} for {url}; retrying in 1s"
            )
        );
    }

    #[test]
    fn classifies_retryable_status_codes() {
        // Retryable: 429, every 5xx, and 403 only when it signals a rate limit.
        for code in 100..=599_u16 {
            for is_rate_limit in [false, true] {
                let expected =
                    code == 429 || (500..=599).contains(&code) || (code == 403 && is_rate_limit);
                assert_eq!(
                    is_retryable_http_status(code, is_rate_limit),
                    expected,
                    "code {code} rate_limit {is_rate_limit}"
                );
            }
        }
        // Literal anchors for the boundaries of the model above.
        assert!(is_retryable_http_status(403, true));
        assert!(!is_retryable_http_status(403, false));
        assert!(is_retryable_http_status(599, false));
        assert!(!is_retryable_http_status(499, true));
    }

    #[test]
    fn calculates_bounded_exponential_backoff() {
        assert_eq!(retry_delay(0).as_millis(), 250);
        assert_eq!(retry_delay(1).as_millis(), 500);
        assert_eq!(retry_delay(2).as_millis(), 1000);
        assert_eq!(retry_delay(3).as_millis(), 2000);
        assert_eq!(retry_delay(4).as_millis(), 4000);
        assert_eq!(retry_delay(5).as_millis(), 5000);
        assert_eq!(retry_delay(10).as_millis(), 5000);
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "combined RateLimitHeaders::parse table"
    )]
    fn rate_limit_headers_parse_resolves_quota_and_retry_state() {
        const DATE: u64 = 784_111_777;
        const NOW: u64 = 1_000_000;
        // (retry-after, x-ratelimit-remaining, x-ratelimit-reset, now, expected)
        type Row<'a> = (
            Option<&'a [u8]>,
            Option<&'a [u8]>,
            Option<&'a [u8]>,
            u64,
            RateLimitHeaders,
        );
        for value in [
            "Sun, 06 Nov 1994 08:49:37 GMT",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
        ] {
            for (now, expected) in [(DATE - 2, 2), (DATE, 0), (DATE + 1, 0), (u64::MAX, 0)] {
                let facts = RateLimitHeaders::parse(
                    Some(value.as_bytes()),
                    Some(b"0"),
                    Some(b"1000000000"),
                    now,
                );
                assert_eq!(
                    facts.retry_after(),
                    Some(Duration::from_secs(expected)),
                    "{value}: now={now}"
                );
            }
        }
        // Pre-epoch or malformed values fall back to quota-reset, or remain Limited with no delay.
        for value in [
            &b"soon"[..],
            &b"+5"[..],
            &b"18446744073709551616x"[..],
            &b"+18446744073709551616"[..],
            &b"Sun, 07 Nov 1994 08:49:37 GMT"[..],
            &b""[..],
            &[0xFF, 0xFE][..],
        ] {
            assert_eq!(
                RateLimitHeaders::parse(Some(value), None, None, DATE),
                RateLimitHeaders::Limited { retry_after: None },
                "{value:?}"
            );
            assert_eq!(
                RateLimitHeaders::parse(
                    Some(value),
                    Some(b"0"),
                    Some((DATE + 2).to_string().as_bytes()),
                    DATE
                )
                .retry_after(),
                Some(Duration::from_secs(2)),
                "{value:?}"
            );
        }

        let limited = |secs| RateLimitHeaders::Limited {
            retry_after: Some(Duration::from_secs(secs)),
        };
        let limited_unknown = RateLimitHeaders::Limited { retry_after: None };
        let cases: [Row<'_>; 15] = [
            (
                None,
                Some(b"59"),
                Some(b"1002400"),
                NOW,
                RateLimitHeaders::NotLimited,
            ),
            (Some(b"0"), Some(b"0"), Some(b"1002400"), NOW, limited(0)),
            (None, Some(b"0"), Some(b"1002400"), NOW, limited(2400)),
            // A reset at or before `now` is already due: no wait.
            (None, Some(b"0"), Some(b"1000000"), NOW, limited(0)),
            (Some(b"2"), Some(b"0"), Some(b"1002400"), NOW, limited(2)),
            (Some(b"2"), Some(b"59"), Some(b"1002400"), NOW, limited(2)),
            (
                None,
                None,
                Some(b"1002400"),
                NOW,
                RateLimitHeaders::NotLimited,
            ),
            (None, Some(b"0"), Some(b"999"), NOW, limited(0)),
            (None, Some(b"0"), Some(b"1002400"), u64::MAX, limited(0)),
            // An invalid hint falls back to backoff.
            (Some(b"soon"), None, None, NOW, limited_unknown),
            (Some(b"1"), None, None, 0, limited(1)),
            (Some(b"soon"), Some(b"59"), None, 0, limited_unknown),
            (None, Some(b"0"), None, 0, limited_unknown),
            (None, Some(b"59"), None, 0, RateLimitHeaders::NotLimited),
            (None, None, None, 0, RateLimitHeaders::NotLimited),
        ];

        for (retry_after, remaining, reset, now, expected) in cases {
            let facts = RateLimitHeaders::parse(retry_after, remaining, reset, now);
            assert_eq!(
                facts, expected,
                "retry-after={retry_after:?} remaining={remaining:?} reset={reset:?} now={now}"
            );
            assert_eq!(
                facts.retry_after(),
                expected.retry_after(),
                "retry-after={retry_after:?} remaining={remaining:?} reset={reset:?} now={now}"
            );
            assert_eq!(
                !matches!(facts, RateLimitHeaders::NotLimited),
                matches!(expected, RateLimitHeaders::Limited { .. }),
                "retry-after={retry_after:?} remaining={remaining:?} reset={reset:?} now={now}"
            );
        }

        for value in [
            &b"18446744073709551616"[..],
            &b"999999999999999999999999999999"[..],
        ] {
            let facts =
                RateLimitHeaders::parse(Some(value), Some(b"0"), Some(b"1000001"), 1_000_000);
            assert_eq!(
                facts.retry_after(),
                Some(Duration::from_secs(u64::MAX)),
                "{value:?}"
            );

            let reset_facts = RateLimitHeaders::parse(None, Some(b"0"), Some(value), 1_000_000);
            assert_eq!(
                reset_facts.retry_after(),
                Some(Duration::from_secs(u64::MAX - 1_000_000)),
                "{value:?}"
            );
        }

        let parse = RateLimitHeaders::parse;
        assert_eq!(
            parse(Some(b"soon"), None, None, 100),
            parse(None, Some(b"0"), None, 100)
        );
        assert_eq!(
            parse(Some(b"2"), None, None, 100),
            parse(None, Some(b"0"), Some(b"102"), 100)
        );
        assert_eq!(
            parse(Some(b"0"), None, None, 100),
            parse(None, Some(b"0"), Some(b"100"), 100)
        );
    }

    #[test]
    fn decides_retry_correctly() {
        let limited = |secs| RateLimitHeaders::Limited {
            retry_after: Some(Duration::from_secs(secs)),
        };
        let max_secs = RETRY_MAX_DELAY_MS / 1000;
        let cases = [
            // (attempt, outcome, expected)
            (
                0,
                RequestOutcome::HttpStatus {
                    status: 500,
                    rate_limit: RateLimitHeaders::NotLimited,
                },
                Some(retry_delay(0)),
            ),
            (
                0,
                RequestOutcome::HttpStatus {
                    status: 429,
                    rate_limit: limited(2),
                },
                Some(Duration::from_secs(2)),
            ),
            (
                0,
                RequestOutcome::HttpStatus {
                    status: 429,
                    rate_limit: limited(10),
                },
                None,
            ),
            (
                0,
                RequestOutcome::HttpStatus {
                    status: 429,
                    rate_limit: limited(max_secs),
                },
                Some(Duration::from_secs(max_secs)),
            ),
            (
                0,
                RequestOutcome::HttpStatus {
                    status: 429,
                    rate_limit: limited(max_secs + 1),
                },
                None,
            ),
            (
                0,
                RequestOutcome::HttpStatus {
                    status: 403,
                    rate_limit: RateLimitHeaders::Limited { retry_after: None },
                },
                Some(retry_delay(0)),
            ),
            (
                0,
                RequestOutcome::HttpStatus {
                    status: 403,
                    rate_limit: RateLimitHeaders::NotLimited,
                },
                None,
            ),
            (
                1,
                RequestOutcome::HttpStatus {
                    status: 429,
                    rate_limit: RateLimitHeaders::Limited { retry_after: None },
                },
                Some(retry_delay(1)),
            ),
            (
                2,
                RequestOutcome::HttpStatus {
                    status: 500,
                    rate_limit: RateLimitHeaders::NotLimited,
                },
                None,
            ),
            (
                0,
                RequestOutcome::HttpStatus {
                    status: 404,
                    rate_limit: RateLimitHeaders::NotLimited,
                },
                None,
            ),
            (
                0,
                RequestOutcome::TransportError { retryable: true },
                Some(retry_delay(0)),
            ),
            (0, RequestOutcome::TransportError { retryable: false }, None),
        ];
        for (attempt, outcome, expected) in cases {
            let got = next_retry_delay(attempt, &outcome);
            assert_eq!(got, expected, "attempt={attempt} outcome={outcome:?}");
        }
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
                let expected = (!trimmed.is_empty())
                    .then(|| Zeroizing::new(format!("Bearer {trimmed}")));
                prop_assert_eq!(format_bearer_token(&raw), expected);
            }
        }
    }
}
