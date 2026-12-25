//! Remote HTTP execution: TLS, authentication, retries, and response error handling.

use std::env;
use std::io::Read;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ureq::Agent;
use ureq::config::RedirectAuthHeaders;
use ureq::http::HeaderValue;
use ureq::tls::{RootCerts, TlsConfig};
use zeroize::Zeroizing;

use crate::core::{
    REMOTE_ERROR_BODY_BYTES, RemoteProvider, RequestAuth, RetryDecision,
    check_response_content_type,
};
use crate::shell::error::IngestError;
use crate::shell::io::{read_capped, write_stderr_line};

const REMOTE_USER_AGENT: &str = concat!("codefeed/", env!("CARGO_PKG_VERSION"));

/// HTTP response headers timeout in seconds for remote API requests.
const REMOTE_TIMEOUT_SECS: u64 = 30;
/// Maximum duration in seconds allowed for whole-archive tarball transfer.
const MAX_ARCHIVE_SECS: u64 = 300;

const _: () = assert!(REMOTE_TIMEOUT_SECS <= MAX_ARCHIVE_SECS);

pub(super) fn build_agent(https_only: bool) -> Agent {
    let tls = TlsConfig::builder().root_certs(RootCerts::WebPki).build();
    let config = Agent::config_builder()
        .user_agent(REMOTE_USER_AGENT)
        .redirect_auth_headers(RedirectAuthHeaders::Never)
        .https_only(https_only)
        .timeout_resolve(Some(Duration::from_secs(REMOTE_TIMEOUT_SECS)))
        .timeout_connect(Some(Duration::from_secs(REMOTE_TIMEOUT_SECS)))
        .timeout_send_request(Some(Duration::from_secs(REMOTE_TIMEOUT_SECS)))
        .timeout_recv_response(Some(Duration::from_secs(REMOTE_TIMEOUT_SECS)))
        .timeout_recv_body(Some(Duration::from_secs(MAX_ARCHIVE_SECS)))
        .timeout_global(Some(Duration::from_secs(MAX_ARCHIVE_SECS)))
        .http_status_as_error(false)
        .tls_config(tls)
        .build();

    Agent::new_with_config(config)
}

/// Downloads up to `max_bytes` from `url` using the same retry and origin policy as [`stream_url`].
pub(super) fn fetch_bytes(
    agent: &Agent,
    provider: RemoteProvider,
    url: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, IngestError> {
    let reader = stream_url(agent, provider, url)?;
    let mut buf = Vec::new();
    let cap = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    read_capped(reader, max_bytes, &mut buf).map_err(|err| IngestError::http(err.to_string()))?;
    if buf.len() > cap {
        return Err(IngestError::invalid_metadata(
            "remote repository metadata exceeds size limit",
        ));
    }
    Ok(buf)
}

/// Opens a response stream for `url`, retrying request failures according to the core policy.
pub(super) fn stream_url(
    agent: &Agent,
    provider: RemoteProvider,
    url: &str,
) -> Result<impl Read + Send + use<>, IngestError> {
    stream_url_with(agent, provider, url, &mut thread::sleep, &mut |msg| {
        write_stderr_line(msg)
    })
}

/// Opens a response stream for `url` with injectable sleep and warning sink.
fn stream_url_with(
    agent: &Agent,
    provider: RemoteProvider,
    url: &str,
    sleep: &mut dyn FnMut(Duration),
    on_warning: &mut dyn FnMut(&str),
) -> Result<impl Read + Send + use<>, IngestError> {
    let mut attempt_count = 0_u32;
    let auth = RequestAuth::resolve(provider, url, |k| env::var(k).ok().map(Zeroizing::new));
    loop {
        let mut req = agent.get(url);
        for (name, value) in auth.headers() {
            req = req.header(name, value);
        }
        match req.call() {
            Ok(resp) if resp.status().is_success() => {
                let content_type = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok());
                if let Err(message) = check_response_content_type(provider, content_type) {
                    return Err(IngestError::http(message));
                }
                return Ok(resp.into_body().into_reader());
            }
            Ok(resp) => {
                let (parts, body) = resp.into_parts();
                let status = parts.status.as_u16();
                let decision = auth.decide_http_failure(
                    url,
                    attempt_count,
                    status,
                    |name| parts.headers.get(name).map(HeaderValue::as_bytes),
                    unix_now_secs(),
                );
                match decision {
                    RetryDecision::Retry { delay, warning } => {
                        attempt_count += 1;
                        on_warning(&warning);
                        drop(body);
                        sleep(delay);
                    }
                    RetryDecision::Abort { retry_after } => {
                        let mut body_bytes = Zeroizing::new(Vec::new());
                        let _ = body
                            .into_reader()
                            .take(REMOTE_ERROR_BODY_BYTES)
                            .read_to_end(&mut body_bytes);
                        return Err(IngestError::Api(Box::new(auth.api_error(
                            status,
                            &body_bytes,
                            retry_after,
                        ))));
                    }
                }
            }
            Err(err) => {
                let detail = err.to_string();
                if let Some((delay, warning)) = auth.decide_transport_retry(
                    url,
                    attempt_count,
                    is_retryable_transport(&err),
                    &detail,
                ) {
                    attempt_count += 1;
                    on_warning(&warning);
                    sleep(delay);
                } else {
                    return Err(IngestError::http(detail));
                }
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    use ureq::http::StatusCode;

    use crate::core::{MAX_ATTEMPTS, MAX_RETRY_DELAY_MS, RemoteApiError, provider_token_env_vars};
    use crate::shell::testing::{MockServer, http_response};

    fn stream(
        provider: RemoteProvider,
        url: &str,
    ) -> Result<impl Read + Send + use<>, IngestError> {
        stream_url(&build_agent(url.starts_with("https://")), provider, url)
    }

    fn expect_api_error<'a>(err: &'a IngestError, context: &str) -> &'a RemoteApiError {
        let IngestError::Api(api) = err else {
            panic!("{context}: expected Api error, got {err}");
        };
        api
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
            let Err(err) = stream(RemoteProvider::Github, &server.url("/test")) else {
                panic!("{value}: expected the original rate-limit error");
            };
            let api = expect_api_error(&err, value);
            assert_eq!(api.status(), 429, "{value}");
            if let Some(exact) = expected_retry_after {
                assert_eq!(api.retry_after(), Some(exact), "{value}");
            }
            assert!(
                api.retry_after()
                    .is_some_and(|delay| delay.as_millis() > u128::from(MAX_RETRY_DELAY_MS)),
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
            let mut sleeps = Vec::new();
            let mut warnings = Vec::new();
            let mut reader = stream_url_with(
                &build_agent(false),
                RemoteProvider::Github,
                &url,
                &mut |delay| sleeps.push(delay),
                &mut |warning| warnings.push(warning.to_string()),
            )
            .unwrap_or_else(|err| panic!("{case}: stream_url should succeed on retry: {err}"));
            let mut body = String::new();
            reader.read_to_string(&mut body).expect("read body");
            assert_eq!(body, "success", "{case}");
            assert_eq!(sleeps.len(), 1, "{case}");
            assert_eq!(warnings.len(), 1, "{case}");

            assert_eq!(server.join().len(), 2, "{case}");
        }
    }

    #[test]
    fn client_error_is_not_retried() {
        let reset = (unix_now_secs() + 2400).to_string();
        // (case, response, status, exact message): a 4xx is terminal, with or without remaining quota.
        let token_hint = format!(
            "(set {} to authenticate or increase rate limits)",
            provider_token_env_vars(RemoteProvider::Github).join(" or ")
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
            let Err(err) = stream(RemoteProvider::Github, &url) else {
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
        let Err(err) = stream(RemoteProvider::Github, &url) else {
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
        assert!(!is_retryable_transport(&ureq::Error::RequireHttpsOnly(
            String::new()
        )));

        let server = MockServer::spawn(1, |_index, _req, _port| b"NOT_HTTP/1.1\r\n\r\n".to_vec());

        let url = server.url("/test");
        assert!(stream(RemoteProvider::Github, &url).is_err());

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
        let Err(err) = stream(RemoteProvider::Gitlab, &server.url("/archive.tar.gz")) else {
            panic!("expected HTML response to fail");
        };
        assert!(matches!(err, IngestError::Http(_)), "{err}");
        assert!(err.to_string().contains("HTML page"), "{err}");
        assert_eq!(server.join().len(), 1);
    }

    #[test]
    fn client_bounds_every_pre_response_phase() {
        let agent = build_agent(true);
        let config = agent.config();
        assert!(config.https_only());
        let timeouts = config.timeouts();
        let bounded = Some(Duration::from_secs(REMOTE_TIMEOUT_SECS));
        assert_eq!(timeouts.resolve, bounded);
        assert_eq!(timeouts.connect, bounded);
        assert_eq!(timeouts.send_request, bounded);
        assert_eq!(timeouts.recv_response, bounded);
        assert_eq!(
            timeouts.recv_body,
            Some(Duration::from_secs(MAX_ARCHIVE_SECS))
        );
        assert_eq!(timeouts.global, Some(Duration::from_secs(MAX_ARCHIVE_SECS)));
    }

    #[test]
    fn https_only_rejects_cleartext_http() {
        let agent = build_agent(true);
        let err = agent
            .get("http://127.0.0.1:9/dest")
            .call()
            .expect_err("https_only agent must reject cleartext HTTP");
        assert!(
            matches!(err, ureq::Error::RequireHttpsOnly(_)),
            "expected RequireHttpsOnly, got {err:?}"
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

        let agent = build_agent(false);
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
}
