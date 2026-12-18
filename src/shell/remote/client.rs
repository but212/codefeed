//! Remote HTTP execution: TLS, authentication, retries, and response error handling.

use std::env;
use std::io::Read;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ureq::config::RedirectAuthHeaders;
use ureq::http::{HeaderValue, Response};
use ureq::tls::{RootCerts, TlsConfig};
use ureq::typestate::WithoutBody;
use ureq::{Agent, Body, RequestBuilder};
use zeroize::Zeroizing;

use crate::core::error::{DomainError, ErrorDetail};
use crate::core::policy::{ARCHIVE_MAX_SECS, REMOTE_ERROR_BODY_BYTES, REMOTE_TIMEOUT_SECS};
use crate::core::remote::{
    Auth, RateLimitHeaders, RemoteProvider, RequestOutcome, api_error, format_bearer_token,
    is_api_url, is_html_content_type, next_retry_delay, retry_warning,
};
use crate::shell::error::IngestError;
use crate::shell::stdio::write_stderr_line;

const REMOTE_USER_AGENT: &str = concat!("codefeed/", env!("CARGO_PKG_VERSION"));

fn build_agent() -> Agent {
    let tls = TlsConfig::builder().root_certs(RootCerts::WebPki).build();
    let config = Agent::config_builder()
        .user_agent(REMOTE_USER_AGENT)
        .redirect_auth_headers(RedirectAuthHeaders::Never)
        .timeout_resolve(Some(Duration::from_secs(REMOTE_TIMEOUT_SECS)))
        .timeout_connect(Some(Duration::from_secs(REMOTE_TIMEOUT_SECS)))
        .timeout_recv_response(Some(Duration::from_secs(REMOTE_TIMEOUT_SECS)))
        .timeout_recv_body(Some(Duration::from_secs(ARCHIVE_MAX_SECS)))
        .http_status_as_error(false)
        .tls_config(tls)
        .build();

    Agent::new_with_config(config)
}

/// Downloads up to `max_bytes` from `url` using the same retry and origin policy as [`stream_url`].
pub(super) fn fetch_bytes(
    provider: RemoteProvider,
    url: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, IngestError> {
    let reader = stream_url(provider, url)?;
    let mut buf = Vec::new();
    let cap = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|err| IngestError::Http(ErrorDetail::new(err.to_string())))?;
    if buf.len() > cap {
        return Err(
            DomainError::invalid_metadata("remote repository metadata exceeds size limit").into(),
        );
    }
    Ok(buf)
}

/// Opens a response stream for `url`, retrying request failures according to the core policy.
pub(super) fn stream_url(
    provider: RemoteProvider,
    url: &str,
) -> Result<impl Read + Send + use<>, IngestError> {
    let agent = build_agent();
    let mut attempt_count = 0_u32;
    let policy = RequestPolicy::new(provider, url, || {
        resolve_token_with(provider.token_env_vars(), |k| env::var(k).ok())
    });
    loop {
        let attempt = match policy.apply(agent.get(url)).call() {
            Ok(resp) if resp.status().is_success() => {
                let content_type = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok());
                if is_html_content_type(content_type) {
                    return Err(IngestError::Http(ErrorDetail::new(format!(
                        "{} returned an HTML page instead of expected content (authentication may be required)",
                        provider.label()
                    ))));
                }
                return Ok(resp.into_body().into_reader());
            }
            result => Attempt::from_result(result),
        };

        if let Some(delay) = next_retry_delay(attempt_count, &attempt.outcome()) {
            attempt_count += 1;
            attempt.warn(provider, attempt_count, url, delay);
            drop(attempt);
            thread::sleep(delay);
        } else {
            return Err(attempt.into_error(provider, policy.auth()));
        }
    }
}

/// Origin-bound request policy pairing `Auth` with the headers permitted for that origin (I-06).
enum RequestPolicy {
    Api {
        provider: RemoteProvider,
        token: Option<Zeroizing<String>>,
    },
    External,
}

impl RequestPolicy {
    fn new(
        provider: RemoteProvider,
        url: &str,
        resolve_token: impl FnOnce() -> Option<Zeroizing<String>>,
    ) -> Self {
        if is_api_url(provider, url) {
            Self::Api {
                provider,
                token: resolve_token(),
            }
        } else {
            Self::External
        }
    }

    const fn auth(&self) -> Auth {
        match self {
            Self::Api { token: Some(_), .. } => Auth::Token,
            Self::Api { token: None, .. } | Self::External => Auth::Anonymous,
        }
    }

    fn apply(&self, mut request: RequestBuilder<WithoutBody>) -> RequestBuilder<WithoutBody> {
        if let Self::Api { provider, token } = self {
            for (name, value) in provider.api_headers() {
                request = request.header(*name, *value);
            }
            if let Some(token) = token {
                request = request.header("Authorization", token.as_str());
            }
        }
        request
    }
}

enum Attempt {
    Status {
        response: Response<Body>,
        rate_limit: RateLimitHeaders,
    },
    Transport(ureq::Error),
}

impl Attempt {
    /// Wraps a call that did not succeed: `Ok` is a non-2xx response, `Err` a transport failure.
    fn from_result(result: Result<Response<Body>, ureq::Error>) -> Self {
        match result {
            Ok(response) => {
                let headers = response.headers();
                let rate_limit = RateLimitHeaders::from_response(
                    |name| headers.get(name).map(HeaderValue::as_bytes),
                    unix_now_secs(),
                );
                Self::Status {
                    response,
                    rate_limit,
                }
            }
            Err(error) => Self::Transport(error),
        }
    }

    fn outcome(&self) -> RequestOutcome {
        match self {
            Self::Status {
                response,
                rate_limit,
            } => RequestOutcome::HttpStatus {
                status: response.status().as_u16(),
                rate_limit: *rate_limit,
            },
            Self::Transport(error) => RequestOutcome::TransportError {
                retryable: is_retryable_transport(error),
            },
        }
    }

    fn warn(&self, provider: RemoteProvider, count: u32, url: &str, delay: Duration) {
        let message = match self {
            Self::Status { response, .. } => retry_warning(
                provider,
                format_args!("HTTP status {}", response.status().as_u16()),
                count,
                url,
                delay,
            ),
            Self::Transport(error) => retry_warning(
                provider,
                format_args!("transport error: {error}"),
                count,
                url,
                delay,
            ),
        };
        write_stderr_line(&message);
    }

    fn into_error(self, provider: RemoteProvider, auth: Auth) -> IngestError {
        match self {
            Self::Status {
                response,
                rate_limit,
            } => {
                let status = response.status();
                let mut body_bytes = Zeroizing::new(Vec::new());
                let _ = response
                    .into_body()
                    .into_reader()
                    .take(REMOTE_ERROR_BODY_BYTES)
                    .read_to_end(&mut body_bytes);
                IngestError::Api(Box::new(api_error(
                    provider,
                    status.as_u16(),
                    &body_bytes,
                    rate_limit.retry_after(),
                    auth,
                )))
            }
            Self::Transport(error) => IngestError::Http(ErrorDetail::new(error.to_string())),
        }
    }
}

const fn is_retryable_transport(error: &ureq::Error) -> bool {
    matches!(
        error,
        ureq::Error::Io(_) | ureq::Error::Timeout(_) | ureq::Error::ConnectionFailed
    )
}

/// Current Unix time in seconds. A clock before the epoch maps to `u64::MAX`, so no reset is ever in the future.
fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(u64::MAX, |now| now.as_secs())
}

fn resolve_token_with<F>(env_vars: &[&str], mut lookup: F) -> Option<Zeroizing<String>>
where
    F: FnMut(&str) -> Option<String>,
{
    env_vars.iter().find_map(|key| {
        let raw = Zeroizing::new(lookup(key)?);
        format_bearer_token(&raw).map(Zeroizing::new)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;

    use ureq::http::{HeaderMap, StatusCode};

    use crate::core::policy::{MAX_ATTEMPTS, RETRY_MAX_DELAY_MS};
    use crate::core::remote::RemoteApiError;
    use crate::shell::testing::{MockServer, http_response};

    fn expect_api_error<'a>(err: &'a IngestError, context: &str) -> &'a RemoteApiError {
        let IngestError::Api(api) = err else {
            panic!("{context}: expected Api error, got {err}");
        };
        api
    }

    fn header_str<'a>(headers: Option<&'a ureq::http::HeaderMap>, name: &str) -> Option<&'a str> {
        headers
            .and_then(|h| h.get(name))
            .and_then(|v| v.to_str().ok())
    }

    #[test]
    fn reads_rate_limit_headers_from_response() {
        let mut headers = ureq::http::HeaderMap::new();
        headers.insert("retry-after", "30".parse().expect("header value"));
        headers.insert("x-ratelimit-remaining", "0".parse().expect("header value"));
        headers.insert("x-ratelimit-reset", "123".parse().expect("header value"));
        let parsed =
            RateLimitHeaders::from_response(|name| headers.get(name).map(HeaderValue::as_bytes), 0);
        assert_eq!(
            parsed,
            RateLimitHeaders::parse(Some(b"30"), Some(b"0"), Some(b"123"), 0)
        );
        assert_eq!(parsed.retry_after(), Some(Duration::from_secs(30)));
    }

    #[test]
    fn long_retry_after_values_do_not_send_a_second_request() {
        for (value, body, expected_retry_after, expected_message) in [
            (
                "3600",
                "rate limited",
                Some(Duration::from_secs(3600)),
                Some(
                    "remote API error: HTTP 429: rate limited (retry available in 3600s) (set GITHUB_TOKEN or GH_TOKEN to authenticate or increase rate limits)",
                ),
            ),
            ("Fri, 31 Dec 9999 23:59:59 GMT", "", None, None),
            ("18446744073709551616", "", None, None),
        ] {
            let server = MockServer::spawn(1, move |_index, _req, _port| {
                http_response(
                    "429 Too Many Requests",
                    &[("Retry-After", value)],
                    body.as_bytes(),
                )
            });
            let Err(err) = stream_url(RemoteProvider::Github, &server.url("/test")) else {
                panic!("{value}: expected the original rate-limit error");
            };
            let api = expect_api_error(&err, value);
            assert_eq!(api.status(), 429, "{value}");
            if let Some(exact) = expected_retry_after {
                assert_eq!(api.retry_after(), Some(exact), "{value}");
            }
            assert!(
                api.retry_after()
                    .is_some_and(|delay| delay.as_millis() > u128::from(RETRY_MAX_DELAY_MS)),
                "{value}: requested delay was discarded"
            );
            if let Some(expected) = expected_message {
                assert_eq!(err.to_string(), expected, "{value}");
            }
            assert_eq!(server.join().len(), 1, "{value}");
        }
    }

    #[test]
    fn transient_failures_are_retried_until_success() {
        let reset = (unix_now_secs() + 2400).to_string();
        // (case, first response): each failure is retried once and the second attempt succeeds.
        let cases = [
            (
                "503 with remaining quota",
                http_response(
                    "503 Service Unavailable",
                    &[
                        ("x-ratelimit-remaining", "59"),
                        ("x-ratelimit-reset", &reset),
                    ],
                    b"unavailable",
                ),
            ),
            (
                "500",
                http_response("500 Internal Server Error", &[], b"error"),
            ),
            (
                // An empty response closes the socket before any status line.
                "dropped connection",
                Vec::new(),
            ),
        ];
        for (case, failure) in cases {
            let server = MockServer::spawn(2, move |index, _req, _port| match index {
                0 => failure.clone(),
                _ => http_response("200 OK", &[], b"success"),
            });

            let url = server.url("/test");
            let mut reader = stream_url(RemoteProvider::Github, &url)
                .unwrap_or_else(|err| panic!("{case}: stream_url should succeed on retry: {err}"));
            let mut body = String::new();
            reader.read_to_string(&mut body).expect("read body");
            assert_eq!(body, "success", "{case}");

            assert_eq!(server.join().len(), 2, "{case}");
        }
    }

    #[test]
    fn client_error_is_not_retried() {
        let reset = (unix_now_secs() + 2400).to_string();
        // (case, response, status, exact message): a 4xx is terminal, with or without remaining quota.
        let token_hint = format!(
            "(set {} to authenticate or increase rate limits)",
            RemoteProvider::Github.token_env_vars().join(" or ")
        );
        let cases = [
            (
                "bare 404",
                http_response("404 Not Found", &[], b"not found"),
                404,
                "HTTP 404: not found".to_string(),
            ),
            (
                "404 with remaining quota",
                http_response(
                    "404 Not Found",
                    &[
                        ("x-ratelimit-remaining", "59"),
                        ("x-ratelimit-reset", &reset),
                    ],
                    b"not found",
                ),
                404,
                "HTTP 404: not found".to_string(),
            ),
            (
                "403 without rate-limit signal",
                http_response("403 Forbidden", &[], b"forbidden"),
                403,
                format!("HTTP 403: forbidden {token_hint}"),
            ),
        ];
        for (case, response, status, message) in cases {
            let server = MockServer::spawn(1, move |_index, _req, _port| response.clone());

            let url = server.url("/test");
            let Err(err) = stream_url(RemoteProvider::Github, &url) else {
                panic!("{case}: expected error");
            };
            let api = expect_api_error(&err, case);
            assert_eq!(api.status(), status, "{case}");
            assert_eq!(api.retry_after(), None, "{case}");
            assert_eq!(
                err.to_string(),
                format!("remote API error: {message}"),
                "{case}"
            );

            let requests = server.join();
            assert_eq!(requests.len(), 1, "{case}");
            let expected_ua_header = format!("user-agent: {REMOTE_USER_AGENT}");
            assert!(
                requests[0]
                    .to_ascii_lowercase()
                    .contains(&expected_ua_header),
                "{case}: HTTP request must transmit expected User-Agent header ({expected_ua_header}): {}",
                requests[0]
            );
        }
    }

    #[test]
    fn retries_up_to_max_budget_and_returns_final_error() {
        let server = MockServer::spawn(MAX_ATTEMPTS, |_index, _req, _port| {
            http_response("503 Service Unavailable", &[], b"unavailable")
        });

        let url = server.url("/test");
        let Err(err) = stream_url(RemoteProvider::Github, &url) else {
            panic!("expected error");
        };
        let api = expect_api_error(&err, "max budget");
        assert_eq!(api.status(), 503);
        assert_eq!(api.retry_after(), None);
        assert_eq!(err.to_string(), "remote API error: HTTP 503: unavailable");

        assert_eq!(server.join().len(), MAX_ATTEMPTS);
    }

    #[test]
    fn does_not_retry_non_transient_transport_error() {
        assert!(is_retryable_transport(&ureq::Error::Timeout(
            ureq::Timeout::Global
        )));
        assert!(is_retryable_transport(&ureq::Error::ConnectionFailed));
        assert!(is_retryable_transport(&ureq::Error::Io(
            std::io::Error::from(std::io::ErrorKind::ConnectionReset)
        )));
        assert!(!is_retryable_transport(&ureq::Error::HostNotFound));
        assert!(!is_retryable_transport(&ureq::Error::Tls("cert error")));

        let server = MockServer::spawn(1, |_index, _req, _port| b"NOT_HTTP/1.1\r\n\r\n".to_vec());

        let url = server.url("/test");
        assert!(stream_url(RemoteProvider::Github, &url).is_err());

        assert_eq!(server.join().len(), 1);
    }

    #[test]
    fn rejects_html_login_page_on_2xx_response() {
        let server = MockServer::spawn(1, |_index, _req, _port| {
            http_response(
                "200 OK",
                &[("Content-Type", "text/html; charset=utf-8")],
                b"<html>Sign in</html>",
            )
        });
        let Err(err) = stream_url(RemoteProvider::Gitlab, &server.url("/archive.tar.gz")) else {
            panic!("expected HTML response to fail");
        };
        assert!(matches!(err, IngestError::Http(_)), "{err}");
        assert!(err.to_string().contains("HTML page"), "{err}");
        assert_eq!(server.join().len(), 1);
    }

    #[test]
    fn reads_gitlab_unprefixed_rate_limit_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("ratelimit-remaining", HeaderValue::from_static("0"));
        headers.insert("ratelimit-reset", HeaderValue::from_static("1042"));
        let parsed = RateLimitHeaders::from_response(
            |name| headers.get(name).map(HeaderValue::as_bytes),
            1000,
        );
        assert_eq!(
            parsed,
            RateLimitHeaders::Limited {
                retry_after: Some(Duration::from_secs(42))
            }
        );
    }

    #[test]
    fn client_bounds_every_pre_response_phase() {
        let timeouts = build_agent().config().timeouts();
        let bounded = Some(Duration::from_secs(REMOTE_TIMEOUT_SECS));
        assert_eq!(timeouts.resolve, bounded);
        assert_eq!(timeouts.connect, bounded);
        assert_eq!(timeouts.recv_response, bounded);
        assert_eq!(
            timeouts.recv_body,
            Some(Duration::from_secs(ARCHIVE_MAX_SECS))
        );
    }

    #[test]
    fn resolves_token_with_correct_precedence_and_trimming() {
        let mock_env = |map: HashMap<&'static str, &'static str>| {
            move |key: &str| map.get(key).copied().map(String::from)
        };

        let gh_vars = RemoteProvider::Github.token_env_vars();
        let gl_vars = RemoteProvider::Gitlab.token_env_vars();
        let cb_vars = RemoteProvider::Codeberg.token_env_vars();

        let env = HashMap::from([("GITHUB_TOKEN", "token_a"), ("GH_TOKEN", "token_b")]);
        assert_eq!(
            resolve_token_with(gh_vars, mock_env(env)),
            Some(Zeroizing::new("Bearer token_a".into()))
        );

        let env = HashMap::from([("GH_TOKEN", "token_b")]);
        assert_eq!(
            resolve_token_with(gh_vars, mock_env(env)),
            Some(Zeroizing::new("Bearer token_b".into()))
        );

        let env = HashMap::from([("GITHUB_TOKEN", "   "), ("GH_TOKEN", "valid_token")]);
        assert_eq!(
            resolve_token_with(gh_vars, mock_env(env)),
            Some(Zeroizing::new("Bearer valid_token".into()))
        );

        let env = HashMap::from([("GITHUB_TOKEN", "")]);
        assert_eq!(resolve_token_with(gh_vars, mock_env(env)), None);

        let env = HashMap::new();
        assert_eq!(resolve_token_with(gh_vars, mock_env(env)), None);

        let gl_env = HashMap::from([("GITLAB_TOKEN", "gl_a"), ("GL_TOKEN", "gl_b")]);
        assert_eq!(
            resolve_token_with(gl_vars, mock_env(gl_env)),
            Some(Zeroizing::new("Bearer gl_a".into()))
        );
        let gl_fallback = HashMap::from([("GL_TOKEN", "gl_b")]);
        assert_eq!(
            resolve_token_with(gl_vars, mock_env(gl_fallback)),
            Some(Zeroizing::new("Bearer gl_b".into()))
        );

        let cb_env = HashMap::from([("CODEBERG_TOKEN", "cb_tok")]);
        assert_eq!(
            resolve_token_with(cb_vars, mock_env(cb_env)),
            Some(Zeroizing::new("Bearer cb_tok".into()))
        );
    }

    #[test]
    fn strips_authorization_header_on_redirect() {
        let server = MockServer::spawn(2, |index, _req, port| match index {
            0 => http_response(
                "302 Found",
                &[("Location", &format!("http://127.0.0.1:{port}/dest"))],
                b"",
            ),
            _ => http_response("200 OK", &[], b"success"),
        });

        let agent = build_agent();
        let url = server.url("/start");
        let resp = agent
            .get(&url)
            .header("Authorization", "Bearer test-token")
            .call()
            .expect("call should follow redirect and succeed");
        assert_eq!(resp.status(), StatusCode::OK);

        let requests = server.join();
        assert_eq!(requests.len(), 2);

        let req1 = &requests[0];
        assert!(
            req1.to_ascii_lowercase()
                .contains("authorization: bearer test-token"),
            "first request must contain authorization header: {req1}"
        );

        let req2 = &requests[1];
        assert!(
            !req2.to_ascii_lowercase().contains("authorization"),
            "redirected request must not contain authorization header: {req2}"
        );
    }

    #[test]
    fn remote_client_request_headers_for_api_and_non_api_origin() {
        const GH_API_URL: &str = "https://api.github.com/repos/foo/bar/tarball";
        const GL_API_URL: &str =
            "https://gitlab.com/api/v4/projects/group%2Frepo/repository/archive.tar.gz";
        const NON_API_URL: &str = "https://codeload.github.com/foo/bar/tar.gz";

        let agent = build_agent();
        let auth_header = Some(Zeroizing::new("Bearer test_token".to_string()));

        let policy_with = |provider, url| RequestPolicy::new(provider, url, || auth_header.clone());
        assert_eq!(
            policy_with(RemoteProvider::Github, NON_API_URL).auth(),
            Auth::Anonymous
        );
        assert_eq!(
            policy_with(RemoteProvider::Github, GL_API_URL).auth(),
            Auth::Anonymous
        );
        assert_eq!(
            policy_with(RemoteProvider::Gitlab, GH_API_URL).auth(),
            Auth::Anonymous
        );
        let non_api =
            policy_with(RemoteProvider::Github, NON_API_URL).apply(agent.get(NON_API_URL));
        let non_api_headers = non_api.headers_ref();
        assert_eq!(non_api_headers.and_then(|h| h.get("Authorization")), None);
        assert_eq!(
            non_api_headers.and_then(|h| h.get("X-Github-Api-Version")),
            None
        );

        assert_eq!(
            policy_with(RemoteProvider::Github, GH_API_URL).auth(),
            Auth::Token
        );
        let github_api =
            policy_with(RemoteProvider::Github, GH_API_URL).apply(agent.get(GH_API_URL));
        let github_headers = github_api.headers_ref();
        assert_eq!(
            header_str(github_headers, "Authorization"),
            Some("Bearer test_token")
        );
        assert_eq!(
            header_str(github_headers, "X-Github-Api-Version"),
            Some("2022-11-28")
        );

        assert_eq!(
            policy_with(RemoteProvider::Gitlab, GL_API_URL).auth(),
            Auth::Token
        );
        let gitlab_api =
            policy_with(RemoteProvider::Gitlab, GL_API_URL).apply(agent.get(GL_API_URL));
        let gitlab_headers = gitlab_api.headers_ref();
        assert_eq!(
            header_str(gitlab_headers, "Authorization"),
            Some("Bearer test_token")
        );
        assert_eq!(
            gitlab_headers.and_then(|h| h.get("X-Github-Api-Version")),
            None
        );

        let policy_without = |provider, url| RequestPolicy::new(provider, url, || None);
        assert_eq!(
            policy_without(RemoteProvider::Github, NON_API_URL).auth(),
            Auth::Anonymous
        );
        assert_eq!(
            policy_without(RemoteProvider::Github, GH_API_URL).auth(),
            Auth::Anonymous
        );
        let api_no_auth =
            policy_without(RemoteProvider::Github, GH_API_URL).apply(agent.get(GH_API_URL));
        let api_no_auth_headers = api_no_auth.headers_ref();
        assert_eq!(
            api_no_auth_headers.and_then(|h| h.get("Authorization")),
            None
        );
        assert_eq!(
            header_str(api_no_auth_headers, "X-Github-Api-Version"),
            Some("2022-11-28")
        );
    }
}
