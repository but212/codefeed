//! GitHub remote-source domain: API/tarball URL helpers, PAX revision parsing, retry policy,
//! and API error types.

use std::fmt::{Display, Formatter, Result, Write as _};
use std::num::IntErrorKind;
use std::ops::Deref;
use std::path::Path;
use std::str;
use std::time::{Duration, UNIX_EPOCH};

use httpdate::parse_http_date;
use zeroize::Zeroizing;

use crate::core::error::{DomainError, sanitize_single_line};
use crate::core::policy::{
    GITHUB_MANAGED_SHORTCODE_LEN, GITHUB_NAME_MAX_LEN, GITHUB_OWNER_MAX_LEN, MAX_ATTEMPTS,
    RETRY_INITIAL_DELAY_MS, RETRY_MAX_DELAY_MS, TOKEN_ENV_VARS,
};

macro_rules! impl_str_newtype {
    ($($ty:ident),+ $(,)?) => {
        $(
            impl Deref for $ty {
                type Target = str;

                fn deref(&self) -> &Self::Target {
                    &self.0
                }
            }

            impl Display for $ty {
                fn fmt(&self, f: &mut Formatter<'_>) -> Result {
                    f.write_str(&self.0)
                }
            }
        )+
    };
}

const GIT_URL_SUFFIX: &str = ".git";

/// Validated GitHub repository name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GithubName(String);

impl GithubName {
    /// Creates a validated GitHub repository name.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidSource`] if `value` is empty, `.`, or `..`,
    /// exceeds the repository name length limit, or contains characters other than
    /// ASCII alphanumerics, `-`, `.`, and `_`.
    pub fn new(value: impl Into<String>) -> std::result::Result<Self, DomainError> {
        let string = value.into();
        let valid = !matches!(string.as_str(), "" | "." | "..")
            && string.len() <= GITHUB_NAME_MAX_LEN
            && string
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'));
        if !valid {
            return Err(DomainError::invalid_source(
                "invalid GitHub repository name",
            ));
        }
        Ok(Self(string))
    }
}

/// Validated GitHub user or organization name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GithubOwner(String);

impl GithubOwner {
    /// Creates a validated GitHub owner name.
    ///
    /// # Examples
    ///
    /// ```
    /// use codefeed::GithubOwner;
    ///
    /// assert_eq!(&*GithubOwner::new("rust-lang")?, "rust-lang");
    /// assert_eq!(&*GithubOwner::new("mona-cat_octo")?, "mona-cat_octo");
    /// assert!(GithubOwner::new("mona-cat_").is_err());
    /// # Ok::<(), codefeed::DomainError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidSource`] if `value` exceeds the owner name length limit
    /// or does not contain a nonempty name made of ASCII alphanumerics and hyphens, optionally
    /// followed by `_` and an ASCII alphanumeric enterprise shortcode of valid length.
    /// The suffix counts toward the owner length limit.
    pub fn new(value: impl Into<String>) -> std::result::Result<Self, DomainError> {
        let name = value.into();
        if name.len() <= GITHUB_OWNER_MAX_LEN {
            let (username, shortcode) = name
                .split_once('_')
                .map_or((name.as_str(), None), |(user, code)| (user, Some(code)));
            if !username.is_empty()
                && username
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && shortcode.is_none_or(|code| {
                    GITHUB_MANAGED_SHORTCODE_LEN.contains(&code.len())
                        && code.bytes().all(|b| b.is_ascii_alphanumeric())
                })
            {
                return Ok(Self(name));
            }
        }
        Err(DomainError::invalid_source("invalid GitHub owner name"))
    }
}

/// Validated non-empty Git revision reference (branch, tag, or commit SHA).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitRef(String);

impl GitRef {
    /// Creates a new `GitRef`, rejecting empty, whitespace-only, `.`, and `..` strings.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidSource`] if `value` is empty, only whitespace, `.`, or `..`.
    pub fn new(value: impl Into<String>) -> std::result::Result<Self, DomainError> {
        let value = value.into();
        let trimmed = value.trim_ascii();
        if trimmed.is_empty() {
            return Err(DomainError::invalid_source("--ref cannot be empty"));
        }
        if trimmed == "." || trimmed == ".." {
            return Err(DomainError::invalid_source("--ref cannot be '.' or '..'"));
        }
        if trimmed.len() == value.len() {
            Ok(Self(value))
        } else {
            Ok(Self(trimmed.to_owned()))
        }
    }
}

impl_str_newtype!(GithubName, GithubOwner, GitRef);

/// Classifies and parses a remote URL into a validated GitHub `(owner, repo)` pair.
///
/// Returns `Ok(None)` for Windows absolute paths or when `value` starts with neither
/// `git@` nor a URL scheme followed by `://`. A leading `://` is a malformed URL,
/// not a local path.
pub(crate) fn parse_github_url(
    value: &str,
) -> std::result::Result<Option<(GithubOwner, GithubName)>, DomainError> {
    if value
        .as_bytes()
        .get(..4)
        .is_some_and(|h| h.eq_ignore_ascii_case(b"git@"))
    {
        return Err(DomainError::unsupported_source(
            "only local paths and public HTTPS GitHub URLs are supported",
        ));
    }
    // A drive-absolute Windows path can begin with a letter followed by `://`.
    if cfg!(windows) && Path::new(value).is_absolute() {
        return Ok(None);
    }
    let Some((scheme, remainder)) = value.split_once("://") else {
        return Ok(None);
    };
    let Some((first, rest)) = scheme.as_bytes().split_first() else {
        return Err(DomainError::invalid_source(
            "repository URL is missing a scheme",
        ));
    };
    if !scheme.eq_ignore_ascii_case("https") {
        if !first.is_ascii_alphabetic()
            || !rest
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            return Ok(None);
        }
        let message = if scheme.eq_ignore_ascii_case("ssh") {
            "only local paths and public HTTPS GitHub URLs are supported"
        } else {
            "only https://github.com/<owner>/<repo> is supported"
        };
        return Err(DomainError::unsupported_source(message));
    }

    let (authority, rest) = match remainder.find(['/', '?', '#']) {
        Some(idx) => (&remainder[..idx], &remainder[idx..]),
        None => (remainder, ""),
    };
    // Never echo a malformed URL: a misplaced delimiter can hide credentials from this check.
    if authority.is_empty() {
        return Err(DomainError::invalid_source(
            "repository URL is missing a host",
        ));
    }
    if authority.contains('@') {
        return Err(DomainError::invalid_source(
            "repository URLs cannot contain credentials",
        ));
    }
    let host = match authority.split_once(':') {
        Some((host, port)) => {
            if port != "443" {
                return Err(DomainError::invalid_source(
                    "repository URL port must be 443",
                ));
            }
            host
        }
        None => authority,
    };
    if !host.eq_ignore_ascii_case("github.com") {
        return Err(DomainError::unsupported_source(
            "only https://github.com/<owner>/<repo> is supported",
        ));
    }
    if rest.contains(['?', '#']) {
        return Err(DomainError::invalid_source(
            "repository URLs cannot contain a query or fragment",
        ));
    }

    let mut parts = rest.split('/').filter(|part| !part.is_empty());
    let (Some(owner), Some(repo_segment), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(DomainError::invalid_source(
            "expected https://github.com/<owner>/<repo>",
        ));
    };

    let repo = repo_segment
        .strip_suffix(GIT_URL_SUFFIX)
        .unwrap_or(repo_segment);
    Ok(Some((GithubOwner::new(owner)?, GithubName::new(repo)?)))
}

pub(crate) const GITHUB_API_BASE_URL: &str = "https://api.github.com";
pub(crate) const GITHUB_API_VERSION: &str = "2022-11-28";

/// Returns `true` when `url` targets the GitHub API origin (`GITHUB_API_BASE_URL`).
#[must_use]
pub(crate) fn is_github_api_url(url: &str) -> bool {
    url.strip_prefix(GITHUB_API_BASE_URL)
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
pub(crate) fn repository_url(owner: &GithubOwner, repo: &GithubName) -> String {
    format!("https://github.com/{owner}/{repo}")
}

/// Constructs the tarball download URL under `base` for the given repository and optional Git reference.
#[must_use]
pub(crate) fn tarball_url(
    base: &str,
    owner: &GithubOwner,
    repo: &GithubName,
    reference: Option<&str>,
) -> String {
    let mut url = format!("{base}/repos/{owner}/{repo}/tarball");

    if let Some(reference) = reference {
        url.push('/');
        for b in reference.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                url.push(b as char);
            } else {
                let _ = write!(url, "%{b:02X}");
            }
        }
    }
    url
}

/// Parses a 40- or 64-hex-character commit SHA from a `comment=<sha>` PAX record.
#[must_use]
pub(crate) fn parse_pax_comment(bytes: &[u8]) -> Option<String> {
    str::from_utf8(bytes).ok()?.lines().find_map(|line| {
        let trimmed = line.trim_ascii();
        let payload = match trimmed.split_once(' ') {
            Some((len, rest)) if len.bytes().all(|b| b.is_ascii_digit()) => rest,
            _ => trimmed,
        };
        let comment = payload.strip_prefix("comment=")?.trim_ascii();

        (matches!(comment.len(), 40 | 64) && comment.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| comment.to_owned())
    })
}

/// Non-success GitHub API response. `Display` renders the message without the error-kind prefix.
///
/// All fields are private: the message is built once from the status and retry delay, so
/// callers read them through accessors and cannot make them disagree with the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubApiError {
    status: u16,
    retry_after: Option<Duration>,
    message: String,
}

impl GithubApiError {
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

impl Display for GithubApiError {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GithubApiError {}

/// Whether the GitHub API request carried a token. A redirect target never receives it
/// (`RedirectAuthHeaders::Never`), so an error from one is classified by the API request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Auth {
    /// No token was sent.
    Anonymous,
    /// A token was sent to the GitHub API origin.
    Token,
}

/// Error for a non-success response. The message names `status`, so the code is the only source.
/// The token hint appears only for an anonymous 403 or 429: a token that was sent is not the fix.
#[must_use]
pub(crate) fn api_error(
    status: u16,
    body: &[u8],
    retry_after: Option<Duration>,
    auth: Auth,
) -> GithubApiError {
    let detail = sanitize_single_line(String::from_utf8_lossy(body));
    let mut message = format!("HTTP {status}: {detail}");
    if let Some(d) = retry_after {
        let _ = write!(message, " (retry available in {}s)", d.as_secs());
    }
    if auth == Auth::Anonymous && matches!(status, 429 | 403) {
        let vars = TOKEN_ENV_VARS.join(" or ");
        let _ = write!(
            message,
            " (set {vars} to authenticate or increase rate limits)"
        );
    }

    GithubApiError {
        status,
        retry_after,
        message,
    }
}

/// Warning printed before retrying a transient GitHub failure.
#[must_use]
pub(crate) fn retry_warning(
    reason: impl Display,
    attempt: usize,
    url: &str,
    delay: Duration,
) -> String {
    let reason = sanitize_single_line(reason.to_string());
    format!(
        "warning: GitHub {reason} on attempt {attempt}/{MAX_ATTEMPTS} for {url}; retrying in {delay:?}"
    )
}

/// Returns `true` if HTTP status code is transient/retryable (HTTP 429, 5xx, or rate-limited 403).
#[must_use]
const fn is_retryable_http_status(status_code: u16, is_rate_limit: bool) -> bool {
    matches!(status_code, 429 | 500..=599) || (status_code == 403 && is_rate_limit)
}

/// Calculates bounded exponential backoff duration for `attempt`.
#[must_use]
const fn retry_delay(attempt: usize) -> Duration {
    let shift = if attempt < 16 { attempt as u32 } else { 16 };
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
        && retry_delay(usize::MAX).as_millis() == RETRY_MAX_DELAY_MS as u128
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
    match trimmed.parse::<u64>() {
        Ok(n) => Some(n),
        // Parsing can overflow before it reaches a trailing non-digit.
        Err(e)
            if *e.kind() == IntErrorKind::PosOverflow
                && trimmed.bytes().all(|b| b.is_ascii_digit()) =>
        {
            Some(u64::MAX)
        }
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
pub(crate) const fn next_retry_delay(attempt: usize, outcome: &RequestOutcome) -> Option<Duration> {
    let (retryable, server_delay) = match outcome {
        RequestOutcome::HttpStatus { status, rate_limit } => (
            is_retryable_http_status(*status, !matches!(rate_limit, RateLimitHeaders::NotLimited)),
            rate_limit.retry_after(),
        ),
        RequestOutcome::TransportError { retryable } => (*retryable, None),
    };
    if attempt >= MAX_ATTEMPTS - 1 || !retryable {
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
    fn github_owner_and_name_apply_uniform_character_rules() -> std::result::Result<(), DomainError>
    {
        assert_eq!(&*GithubOwner::new("-foo--bar-")?, "-foo--bar-");
        assert_eq!(&*GithubOwner::new("-foo--bar-_octo")?, "-foo--bar-_octo");
        assert_eq!(&*GithubName::new("repo.git")?, "repo.git");
        Ok(())
    }

    #[test]
    fn origin_classification_identifies_github_api_correctly() {
        let cases = [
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
        ];
        for (url, expected) in cases {
            assert_eq!(
                is_github_api_url(url),
                expected,
                "unexpected GitHub API origin classification for: {url}"
            );
        }
    }

    #[test]
    fn builds_repository_and_tarball_urls() {
        const PREFIX: &str = "https://api.github.com/repos/o/r/tarball/";
        let owner = |s: &str| GithubOwner::new(s).unwrap();
        let name = |s: &str| GithubName::new(s).unwrap();
        assert_eq!(
            repository_url(&owner("but212"), &name("codefeed")),
            "https://github.com/but212/codefeed"
        );
        assert_eq!(
            tarball_url(
                GITHUB_API_BASE_URL,
                &owner("rust-lang"),
                &name("cargo"),
                None
            ),
            "https://api.github.com/repos/rust-lang/cargo/tarball"
        );
        assert_eq!(
            tarball_url(
                GITHUB_API_BASE_URL,
                &owner("rust-lang"),
                &name("cargo"),
                Some("main")
            ),
            "https://api.github.com/repos/rust-lang/cargo/tarball/main"
        );
        assert_eq!(
            tarball_url(
                GITHUB_API_BASE_URL,
                &owner("owner"),
                &name("repo"),
                Some("feature/test")
            ),
            "https://api.github.com/repos/owner/repo/tarball/feature%2Ftest"
        );
        assert_eq!(
            tarball_url(
                "http://127.0.0.1:8080",
                &owner("owner"),
                &name("repo"),
                Some("main")
            ),
            "http://127.0.0.1:8080/repos/owner/repo/tarball/main"
        );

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
                tarball_url(GITHUB_API_BASE_URL, &o, &r, Some(&c.to_string())),
                format!("{PREFIX}{expected}"),
                "{c:?}"
            );
        }
        assert_eq!(
            tarball_url(GITHUB_API_BASE_URL, &o, &r, Some("\u{e9}")),
            format!("{PREFIX}%C3%A9")
        );
    }

    #[test]
    fn parses_git_archive_pax_comment() {
        let pax_header = b"52 comment=c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950\n";
        assert_eq!(
            parse_pax_comment(pax_header),
            Some("c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950".into())
        );

        let direct_comment = b"comment=c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950\n";
        assert_eq!(
            parse_pax_comment(direct_comment),
            Some("c1863c8b05c5d2db4030bc8c8a7d2f10bda4a950".into())
        );

        let invalid = b"52 comment=not-a-sha\n";
        assert_eq!(parse_pax_comment(invalid), None);

        // A non-UTF-8 PAX record is not a commit SHA, and the parser must not panic.
        let non_utf8 = b"comment=\xFF\xFEc1863c8b05c5d2db4030bc8c8a7d2f10bda4a950\n";
        assert_eq!(parse_pax_comment(non_utf8), None);

        // Only exactly 40 or 64 hex characters are a commit SHA.
        let boundary = [
            ("a".repeat(39), false),
            ("a".repeat(40), true),
            ("a".repeat(41), false),
            ("a".repeat(63), false),
            ("a".repeat(64), true),
            ("a".repeat(65), false),
        ];
        for (sha, valid) in boundary {
            let line = format!("comment={sha}\n");
            assert_eq!(parse_pax_comment(line.as_bytes()).is_some(), valid, "{sha}");
        }
        let non_hex = format!("comment={}g\n", "a".repeat(39));
        assert_eq!(parse_pax_comment(non_hex.as_bytes()), None);

        let empty = b"";
        assert_eq!(parse_pax_comment(empty), None);

        // Only a decimal length may precede the record; any other prefix word voids it.
        let prefixed = format!("ab comment={}\n", "a".repeat(40));
        assert_eq!(parse_pax_comment(prefixed.as_bytes()), None);
    }

    #[test]
    fn api_error_message_keeps_literal_contract_text() {
        // Literal anchors for the oracle in `api_error_message_is_exact_for_every_http_status_code_and_auth`.
        assert_eq!(TOKEN_ENV_VARS, ["GITHUB_TOKEN", "GH_TOKEN"]);
        const TOKEN_HINT: &str =
            "(set GITHUB_TOKEN or GH_TOKEN to authenticate or increase rate limits)";
        let err = api_error(
            429,
            b"rate limit",
            Some(Duration::from_secs(7)),
            Auth::Anonymous,
        );
        assert_eq!(
            err.to_string(),
            format!("HTTP 429: rate limit (retry available in 7s) {TOKEN_HINT}")
        );

        let err = api_error(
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
                api_error(404, b"x", Some(retry), Auth::Anonymous).to_string(),
                format!("HTTP 404: x (retry available in {expected_secs}s)"),
                "retry {retry:?}"
            );
        }
    }

    #[test]
    fn api_error_message_is_exact_for_every_http_status_code_and_auth() {
        // Exact message the contract requires. Only an anonymous 403 or 429 carries the token hint.
        let expected_message = |status: u16, auth: Auth, detail: &str, retry: &str| -> String {
            const TOKEN_HINT: &str =
                "(set GITHUB_TOKEN or GH_TOKEN to authenticate or increase rate limits)";
            if auth == Auth::Anonymous && matches!(status, 403 | 429) {
                format!("HTTP {status}: {detail}{retry} {TOKEN_HINT}")
            } else {
                format!("HTTP {status}: {detail}{retry}")
            }
        };
        for auth in [Auth::Anonymous, Auth::Token] {
            for status in 100..=599_u16 {
                let err = api_error(status, b"x", None, auth);
                assert_eq!(err.status(), status);
                assert_eq!(err.retry_after(), None, "status {status} {auth:?}");
                assert_eq!(
                    err.to_string(),
                    expected_message(status, auth, "x", ""),
                    "status {status} {auth:?}"
                );

                let err = api_error(status, b"x", Some(Duration::from_millis(1900)), auth);
                assert_eq!(err.retry_after(), Some(Duration::from_millis(1900)));
                assert_eq!(
                    err.to_string(),
                    expected_message(status, auth, "x", " (retry available in 1s)"),
                    "status {status} {auth:?} with retry"
                );
            }
        }
    }

    #[test]
    fn retry_messages_match_attempt_delay_and_transport_text() {
        let url = "https://api.github.com/repos/o/r/tarball";
        assert_eq!(
            retry_warning(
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

        const NOW: u64 = 1_000_000;
        // (retry-after, x-ratelimit-remaining, x-ratelimit-reset, now, expected)
        type Row<'a> = (
            Option<&'a [u8]>,
            Option<&'a [u8]>,
            Option<&'a [u8]>,
            u64,
            RateLimitHeaders,
        );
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

    #[test]
    fn git_ref_validates_and_provides_slice_access() {
        let valid = GitRef::new("v1.0.0").unwrap();
        assert_eq!(&*valid, "v1.0.0");

        let untrimmed = GitRef::new("  main\t\n").unwrap();
        assert_eq!(&*untrimmed, "main");

        let owned_clean = GitRef::new(String::from("release/1.0")).unwrap();
        assert_eq!(&*owned_clean, "release/1.0");

        let owned_trimmed = GitRef::new(String::from("  dév\t")).unwrap();
        assert_eq!(&*owned_trimmed, "dév");

        assert!(GitRef::new("").is_err());
        assert!(GitRef::new("   ").is_err());
        assert!(GitRef::new("\t\n").is_err());
        assert!(
            matches!(GitRef::new("."), Err(DomainError::InvalidSource(m)) if m.contains("--ref cannot be '.' or '..'"))
        );
        assert!(
            matches!(GitRef::new(".."), Err(DomainError::InvalidSource(m)) if m.contains("--ref cannot be '.' or '..'"))
        );

        let mut padded = String::from("  main");
        padded.push_str(&" ".repeat(64 * 1024));
        let reference = GitRef::new(padded).unwrap();
        assert_eq!(&*reference, "main");
        assert_eq!(reference.0.capacity(), String::from("main").capacity());
    }
}
