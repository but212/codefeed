//! Pure HTTP retry, rate-limit state machine, and API error formatting.

use std::fmt::{Display, Formatter, Result, Write as _};
use std::time::{Duration, UNIX_EPOCH};

use httpdate::parse_http_date;

use crate::core::error::{ErrorDetail, sanitize_single_line};

/// Maximum total HTTP request attempts.
pub(crate) const MAX_ATTEMPTS: usize = 3;
/// Base initial delay in milliseconds for exponential backoff.
const RETRY_INITIAL_DELAY_MS: u64 = 250;
/// Maximum delay cap in milliseconds for exponential backoff.
pub(crate) const MAX_RETRY_DELAY_MS: u64 = 5_000;

/// Non-success remote API response. `Display` renders the message without the error-kind prefix.
///
/// All fields are private: the message is built once from the status and retry delay, so
/// callers read them through accessors and cannot make them disagree with the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteApiError {
    status: u16,
    retry_after: Option<Duration>,
    message: ErrorDetail,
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

/// Error for a non-success response. The message names `status`, so the code is the only source.
/// The token hint appears only for an anonymous 403 or 429: a token that was sent is not the fix.
#[must_use]
pub(super) fn api_error(
    token_env_vars: &[&str],
    status: u16,
    body: &[u8],
    retry_after: Option<Duration>,
    authenticated: bool,
) -> RemoteApiError {
    let detail = String::from_utf8_lossy(body);
    let mut message = format!("HTTP {status}: {detail}");
    if let Some(d) = retry_after {
        let _ = write!(message, " (retry available in {}s)", d.as_secs());
    }
    if !authenticated && matches!(status, 429 | 403) {
        let vars = token_env_vars.join(" or ");
        let _ = write!(
            message,
            " (set {vars} to authenticate or increase rate limits)"
        );
    }

    RemoteApiError {
        status,
        retry_after,
        message: ErrorDetail::new(message),
    }
}

/// Warning printed before retrying a transient remote failure.
#[must_use]
pub(super) fn retry_warning(
    provider_label: &str,
    reason: impl Display,
    attempt: u32,
    url: &str,
    delay: Duration,
) -> String {
    let reason = sanitize_single_line(reason.to_string());
    let url = sanitize_single_line(url);
    format!(
        "warning: {provider_label} {reason} on attempt {attempt}/{MAX_ATTEMPTS} for {url}; retrying in {delay:?}"
    )
}

/// Returns `true` if HTTP status code is transient/retryable (HTTP 429, 5xx, or rate-limited 403).
#[must_use]
const fn is_retryable_status(status_code: u16, is_rate_limit: bool) -> bool {
    matches!(status_code, 429 | 500..=599) || (status_code == 403 && is_rate_limit)
}

/// Calculates bounded exponential backoff duration for `attempt`.
#[must_use]
const fn retry_delay(attempt: u32) -> Duration {
    let shift = if attempt < 16 { attempt } else { 16 };
    let multiplier = 1_u64 << shift;
    let exp = RETRY_INITIAL_DELAY_MS.saturating_mul(multiplier);
    Duration::from_millis(if exp < MAX_RETRY_DELAY_MS {
        exp
    } else {
        MAX_RETRY_DELAY_MS
    })
}

const _: () = assert!(
    MAX_ATTEMPTS >= 1
        && RETRY_INITIAL_DELAY_MS > 0
        && RETRY_INITIAL_DELAY_MS <= MAX_RETRY_DELAY_MS
        && retry_delay(0).as_millis() == RETRY_INITIAL_DELAY_MS as u128
        && retry_delay(u32::MAX).as_millis() == MAX_RETRY_DELAY_MS as u128
);

/// Rate-limit facts from one response's headers. The shell reads the raw values; this type decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RateLimitHeaders {
    /// No `Retry-After` header and quota is not exhausted.
    NotLimited,
    /// `Retry-After` was present or quota was exhausted, with an optional resolved wait.
    Limited { retry_after: Option<Duration> },
}

/// Parses a trimmed decimal integer, saturating all-digit overflow to `u64::MAX`.
fn parse_saturating_u64(value: &str) -> Option<u64> {
    let trimmed = value.trim_ascii();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(trimmed.parse::<u64>().unwrap_or(u64::MAX))
}

/// Resolves a Unix epoch timestamp in seconds against `now_secs`; due or past timestamps wait 0.
const fn wait_until(target_secs: u64, now_secs: u64) -> Duration {
    Duration::from_secs(target_secs.saturating_sub(now_secs))
}

impl RateLimitHeaders {
    /// Parses raw header bytes against `now_secs`, where `None` means the header was absent.
    /// A present but non-UTF-8 `Retry-After` still marks the response rate-limited with no delay.
    #[must_use]
    fn parse(
        retry_after: Option<&[u8]>,
        remaining: Option<&[u8]>,
        reset: Option<&[u8]>,
        now_secs: u64,
    ) -> Self {
        let retry_text = retry_after.and_then(|b| str::from_utf8(b).ok());
        let delay = retry_text
            .and_then(|v| parse_http_date(v.trim_ascii()).ok())
            // A date before the Unix epoch (only reachable if a parser accepted one) waits 0,
            // matching the clamp already applied to due or past post-epoch timestamps.
            .map(|date| date.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO))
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
            .is_some_and(|v| v.trim_ascii() == "0");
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
    pub(super) const fn retry_after(self) -> Option<Duration> {
        match self {
            Self::Limited { retry_after } => retry_after,
            Self::NotLimited => None,
        }
    }

    /// Resolves rate-limit headers from an HTTP response header lookup, preferring `x-ratelimit-*`
    /// over GitLab's unprefixed `ratelimit-*`.
    #[must_use]
    pub(super) fn from_response<'a>(
        lookup: impl Fn(&str) -> Option<&'a [u8]>,
        now_secs: u64,
    ) -> Self {
        let (remaining, reset) = match lookup("x-ratelimit-remaining") {
            Some(rem) => (Some(rem), lookup("x-ratelimit-reset")),
            None => (lookup("ratelimit-remaining"), lookup("ratelimit-reset")),
        };
        Self::parse(lookup("retry-after"), remaining, reset, now_secs)
    }
}

/// Outcome of a single HTTP attempt used to decide whether to retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RequestOutcome {
    /// Server responded with an HTTP status code and parsed rate-limit headers.
    HttpStatus {
        status: u16,
        rate_limit: RateLimitHeaders,
    },
    /// Request failed before receiving a response.
    TransportError { retryable: bool },
}

/// Returns the backoff delay if `outcome` at zero-based `attempt` should be retried, or `None` to fail.
#[must_use]
pub(super) const fn next_retry_delay(attempt: u32, outcome: &RequestOutcome) -> Option<Duration> {
    let (retryable, server_delay) = match outcome {
        RequestOutcome::HttpStatus { status, rate_limit } => (
            is_retryable_status(*status, !matches!(rate_limit, RateLimitHeaders::NotLimited)),
            rate_limit.retry_after(),
        ),
        RequestOutcome::TransportError { retryable } => (*retryable, None),
    };
    if (attempt as u64) >= (MAX_ATTEMPTS as u64) - 1 || !retryable {
        return None;
    }
    match server_delay {
        Some(d) if d.as_millis() > MAX_RETRY_DELAY_MS as u128 => None,
        Some(d) => Some(d),
        None => Some(retry_delay(attempt)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_error_message_keeps_literal_contract_text() {
        let env_vars = &["GITHUB_TOKEN", "GH_TOKEN"];
        let err = api_error(
            env_vars,
            400,
            b"error\twith\nnewlines\r\nand\x1b[31mANSI\x07bell\x7fdel\x80c1",
            None,
            false,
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
                api_error(env_vars, 404, b"x", Some(retry), false).to_string(),
                format!("HTTP 404: x (retry available in {expected_secs}s)"),
                "retry {retry:?}"
            );
        }
    }

    #[test]
    fn api_error_message_is_exact_for_every_http_status_code_and_auth() {
        let expected_message =
            |token_hint: &str, status: u16, authenticated: bool, detail: &str, retry: &str| {
                if !authenticated && matches!(status, 403 | 429) {
                    format!("HTTP {status}: {detail}{retry} {token_hint}")
                } else {
                    format!("HTTP {status}: {detail}{retry}")
                }
            };
        for (vars, token_hint) in [
            (
                &["GITHUB_TOKEN", "GH_TOKEN"][..],
                "(set GITHUB_TOKEN or GH_TOKEN to authenticate or increase rate limits)",
            ),
            (
                &["GITLAB_TOKEN", "GL_TOKEN"][..],
                "(set GITLAB_TOKEN or GL_TOKEN to authenticate or increase rate limits)",
            ),
            (
                &["CODEBERG_TOKEN"][..],
                "(set CODEBERG_TOKEN to authenticate or increase rate limits)",
            ),
        ] {
            for authenticated in [false, true] {
                for status in 100..=599_u16 {
                    let err = api_error(vars, status, b"x", None, authenticated);
                    assert_eq!(err.status(), status);
                    assert_eq!(
                        err.retry_after(),
                        None,
                        "{vars:?} status {status} {authenticated}"
                    );
                    assert_eq!(
                        err.to_string(),
                        expected_message(token_hint, status, authenticated, "x", ""),
                        "{vars:?} status {status} {authenticated}"
                    );

                    let err = api_error(
                        vars,
                        status,
                        b"x",
                        Some(Duration::from_millis(1900)),
                        authenticated,
                    );
                    assert_eq!(err.retry_after(), Some(Duration::from_millis(1900)));
                    assert_eq!(
                        err.to_string(),
                        expected_message(
                            token_hint,
                            status,
                            authenticated,
                            "x",
                            " (retry available in 1s)"
                        ),
                        "{vars:?} status {status} {authenticated} with retry"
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
                "GitHub",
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
                "GitHub",
                format_args!("transport error: {}", "connection\treset\nby peer"),
                2,
                url,
                Duration::from_secs(1)
            ),
            format!(
                "warning: GitHub transport error: connection reset by peer on attempt 2/{MAX_ATTEMPTS} for {url}; retrying in 1s"
            )
        );
        assert_eq!(
            retry_warning(
                "GitHub",
                "HTTP status 503",
                1,
                "https://api.github.com/\x1b[31m\nspoof",
                Duration::from_millis(250)
            ),
            format!(
                "warning: GitHub HTTP status 503 on attempt 1/{MAX_ATTEMPTS} for https://api.github.com/\u{FFFD}[31m spoof; retrying in 250ms"
            )
        );
    }

    #[test]
    fn classifies_retryable_status_codes() {
        for code in 100..=599_u16 {
            for is_rate_limit in [false, true] {
                let expected =
                    code == 429 || (500..=599).contains(&code) || (code == 403 && is_rate_limit);
                assert_eq!(
                    is_retryable_status(code, is_rate_limit),
                    expected,
                    "code {code} rate_limit {is_rate_limit}"
                );
            }
        }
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
        for value in [
            &b"soon"[..],
            &b"+5"[..],
            "\u{00A0}5".as_bytes(),
            "\u{00A0}Sun, 06 Nov 1994 08:49:37 GMT".as_bytes(),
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
        let cases: [Row<'_>; 16] = [
            (
                None,
                Some(b"59"),
                Some(b"1002400"),
                NOW,
                RateLimitHeaders::NotLimited,
            ),
            (
                None,
                Some("\u{00A0}0".as_bytes()),
                Some(b"1002400"),
                NOW,
                RateLimitHeaders::NotLimited,
            ),
            (Some(b"0"), Some(b"0"), Some(b"1002400"), NOW, limited(0)),
            (None, Some(b"0"), Some(b"1002400"), NOW, limited(2400)),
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
        // `from_response` pairs `remaining` and `reset` from the same header prefix.
        let mixed = RateLimitHeaders::from_response(
            |name| match name {
                "x-ratelimit-remaining" => Some(b"0"),
                "ratelimit-reset" => Some(b"1002400"),
                _ => None,
            },
            NOW,
        );
        assert_eq!(mixed, limited_unknown);
        let unprefixed = RateLimitHeaders::from_response(
            |name| match name {
                "ratelimit-remaining" => Some(b"0"),
                "ratelimit-reset" => Some(b"1002400"),
                _ => None,
            },
            NOW,
        );
        assert_eq!(unprefixed, limited(2400));
    }

    #[test]
    fn decides_retry_correctly() {
        let limited = |secs| RateLimitHeaders::Limited {
            retry_after: Some(Duration::from_secs(secs)),
        };
        let max_secs = MAX_RETRY_DELAY_MS / 1000;
        let cases = [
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
}

/// Kani proof harnesses for pure retry-timing invariants. Compiled and verified only by
/// `cargo kani` (`cfg(kani)` is set by the verifier); never built by normal `cargo build`/`test`.
#[cfg(kani)]
mod kani_proofs {
    use super::*;

    /// `retry_delay` never exceeds `MAX_RETRY_DELAY_MS` and is non-decreasing in `attempt`.
    #[kani::proof]
    fn retry_delay_is_bounded_and_monotonic() {
        let attempt: u32 = kani::any();
        let delay = retry_delay(attempt);
        assert!(delay.as_millis() <= MAX_RETRY_DELAY_MS as u128);

        let earlier: u32 = kani::any();
        let later: u32 = kani::any();
        kani::assume(earlier <= later);
        assert!(retry_delay(earlier) <= retry_delay(later));
    }

    /// `wait_until` never underflows and matches saturating semantics: a due or past target waits
    /// 0, otherwise the exact remaining seconds.
    #[kani::proof]
    fn wait_until_is_saturating() {
        let target_secs: u64 = kani::any();
        let now_secs: u64 = kani::any();
        let delay = wait_until(target_secs, now_secs);
        // Reference model written with branches, not `saturating_sub`, so the proof checks the
        // implementation independently instead of restating it.
        let expected = if target_secs > now_secs {
            target_secs - now_secs
        } else {
            0
        };
        assert_eq!(delay.as_secs(), expected);
    }
}
