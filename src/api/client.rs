//! The [`ModelClient`] seam and its `reqwest`-backed [`AnthropicClient`].
//!
//! [`ModelClient`] is the single, narrow trait the rest of the crate uses to reach the
//! model: one method, [`ModelClient::complete`]. Keeping the surface this small is what
//! lets the loop be unit-tested against a mock (via `mockall`, see the tests) and lets a
//! future streaming or replay backend slot in without touching a caller.
//!
//! [`AnthropicClient`] is the production implementation: it POSTs to
//! `{base_url}/v1/messages` with the Anthropic auth headers, a 600-second request timeout,
//! and up to two automatic retries with exponential backoff and jitter on transient
//! failures ([`ApiError::is_retryable`]), honoring a `retry-after` header when present.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::api::error::ApiError;
use crate::api::types::{MessagesRequest, MessagesResponse};
use crate::config::ApiKey;

/// The Anthropic API version pinned in the `anthropic-version` header.
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// The per-request timeout. Long enough for a big generation; a request that exceeds it is
/// treated as a hard failure, not retried (see [`ApiError::is_retryable`]).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(600);

/// The seam between the rest of the crate and the model.
///
/// The loop, subagents, and (later) the server all drive the model through this trait, so
/// the network lives behind exactly one method. `#[automock]` (test builds only) generates
/// `MockModelClient` for scripting multi-turn conversations without a network.
#[cfg_attr(test, mockall::automock)]
#[async_trait::async_trait]
pub trait ModelClient: Send + Sync {
    /// Send one request and return the model's complete (non-streaming) response.
    async fn complete(&self, req: MessagesRequest) -> Result<MessagesResponse, ApiError>;
}

/// How the client retries transient failures.
#[derive(Debug, Clone)]
struct RetryPolicy {
    /// Maximum retries after the initial attempt.
    max_retries: u32,
    /// Base backoff delay, doubled each attempt.
    base_delay: Duration,
    /// Upper bound on any single backoff or honored `retry-after`, so a hostile or huge
    /// value cannot hang the process.
    max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 2,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(60),
        }
    }
}

/// A `reqwest`-backed [`ModelClient`] for the first-party (or any compatible) Messages API.
pub struct AnthropicClient {
    http: reqwest::Client,
    base_url: String,
    api_key: ApiKey,
    retry: RetryPolicy,
}

impl AnthropicClient {
    /// Build a client for `base_url`, authenticating with `api_key`.
    ///
    /// A trailing slash on `base_url` is tolerated. Fails only if the HTTP client cannot
    /// be constructed (e.g. the TLS backend fails to initialize).
    pub fn new(base_url: impl Into<String>, api_key: ApiKey) -> Result<Self, ApiError> {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()?;
        Ok(Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key,
            retry: RetryPolicy::default(),
        })
    }

    /// The `POST` target for this client.
    fn messages_url(&self) -> String {
        format!("{}/v1/messages", self.base_url)
    }

    /// One attempt: send the request, then map the response to either a decoded
    /// [`MessagesResponse`] or an [`ApiError`]. Retry-relevant header values
    /// (`request-id`, `retry-after`) are read before the body is consumed and folded into
    /// any [`ApiError::Http`].
    async fn try_once(
        &self,
        url: &str,
        req: &MessagesRequest,
    ) -> Result<MessagesResponse, ApiError> {
        let response = self
            .http
            .post(url)
            .header("x-api-key", self.api_key.expose())
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(req)
            .send()
            .await?;

        let status = response.status();
        let request_id = header_string(response.headers(), "request-id");
        let retry_after = parse_retry_after(response.headers());
        let body = response.text().await?;

        if status.is_success() {
            serde_json::from_str::<MessagesResponse>(&body).map_err(ApiError::decode)
        } else {
            Err(ApiError::from_error_body(
                status.as_u16(),
                &body,
                request_id,
                retry_after,
            ))
        }
    }

    /// The delay before retry `attempt` (0-based): the server's `retry_after` if given
    /// (capped), else exponential backoff (`base * 2^attempt`, capped) plus jitter.
    fn delay_for(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        if let Some(after) = retry_after {
            return after.min(self.retry.max_delay);
        }
        let factor = 1u32.checked_shl(attempt).unwrap_or(u32::MAX);
        let backoff = self
            .retry
            .base_delay
            .checked_mul(factor)
            .unwrap_or(self.retry.max_delay)
            .min(self.retry.max_delay);
        backoff + jitter(backoff)
    }

    /// Build a hermetic client for tests: a fast retry policy so backoff does not slow the
    /// suite, and `.no_proxy()` so an ambient `HTTP(S)_PROXY` in the developer's or CI's
    /// shell cannot divert a request away from the loopback mock server (which would make
    /// the wiremock tests touch the real network, forbidden by `AGENTS.md`).
    #[cfg(test)]
    fn for_tests(base_url: impl Into<String>, api_key: ApiKey) -> Self {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .no_proxy()
            .build()
            .expect("test HTTP client builds");
        Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key,
            retry: RetryPolicy {
                max_retries: 2,
                base_delay: Duration::from_millis(1),
                max_delay: Duration::from_secs(5),
            },
        }
    }
}

#[async_trait::async_trait]
impl ModelClient for AnthropicClient {
    #[tracing::instrument(
        skip(self, req),
        fields(model = %req.model, base_url = %self.base_url),
    )]
    async fn complete(&self, req: MessagesRequest) -> Result<MessagesResponse, ApiError> {
        let url = self.messages_url();
        let mut attempt = 0u32;
        loop {
            match self.try_once(&url, &req).await {
                Ok(response) => return Ok(response),
                Err(error) if attempt < self.retry.max_retries && error.is_retryable() => {
                    let delay = self.delay_for(attempt, error.retry_after());
                    tracing::warn!(
                        attempt = attempt + 1,
                        max_retries = self.retry.max_retries,
                        delay_ms = delay.as_millis() as u64,
                        error = %error,
                        "retrying Messages API request after a transient failure"
                    );
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

/// Read a response header as an owned `String`, if present and valid UTF-8.
fn header_string(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// Parse a `retry-after` header expressed in whole seconds. The HTTP-date form is not
/// honored (the API sends seconds); an unparseable value is ignored.
fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    header_string(headers, "retry-after")?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

/// A cheap, dependency-free jitter in `[0, base)`.
///
/// Retry jitter needs spread to decorrelate concurrent clients, not cryptographic
/// randomness, so it is derived from the current time's sub-second nanos rather than
/// pulling in a PRNG crate.
fn jitter(base: Duration) -> Duration {
    if base.is_zero() {
        return Duration::ZERO;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.subsec_nanos())
        .unwrap_or(0);
    let permille = u32::from((nanos % 1000) as u16);
    (base * permille) / 1000
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::api::types::{Content, MessageParam, Role};

    const TEXT_END_TURN: &str = include_str!("../../test-fixtures/api/text_end_turn.json");
    const ERROR_401: &str = include_str!("../../test-fixtures/api/error_401.json");

    fn a_request() -> MessagesRequest {
        MessagesRequest {
            model: "claude-opus-4-8".to_string(),
            max_tokens: 64,
            system: None,
            messages: vec![MessageParam::user_text("hi")],
            tools: None,
        }
    }

    /// A hermetic client pointed at `server`, with the fast test retry policy.
    fn client_for(server: &MockServer) -> AnthropicClient {
        AnthropicClient::for_tests(server.uri(), ApiKey::new("test-key"))
    }

    #[tokio::test]
    async fn success_path_sends_headers_and_parses_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "test-key"))
            .and(header("anthropic-version", ANTHROPIC_VERSION))
            .respond_with(ResponseTemplate::new(200).set_body_string(TEXT_END_TURN))
            .expect(1)
            .mount(&server)
            .await;

        let response = client_for(&server).complete(a_request()).await.unwrap();
        assert_eq!(response.text(), "Hello! How can I help you today?");
    }

    #[tokio::test]
    async fn unauthorized_maps_to_http_error_with_hint() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401).set_body_string(ERROR_401))
            .mount(&server)
            .await;

        let error = client_for(&server).complete(a_request()).await.unwrap_err();
        match &error {
            ApiError::Http {
                status, message, ..
            } => {
                assert_eq!(*status, 401);
                assert_eq!(message, "invalid x-api-key");
            }
            other => panic!("expected Http, got {other:?}"),
        }
        assert!(error.help().unwrap().contains("ANTHROPIC_API_KEY"));
    }

    #[tokio::test]
    async fn retries_on_500_then_succeeds() {
        let server = MockServer::start().await;
        // The 500 mock is consumable (up_to_n_times(1)); once spent, the 200 mock serves
        // the retry. This is the sequenced-response pattern wiremock supports and mockito
        // does not.
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500).set_body_string("upstream boom"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(TEXT_END_TURN))
            .mount(&server)
            .await;

        let response = client_for(&server).complete(a_request()).await.unwrap();
        assert_eq!(response.text(), "Hello! How can I help you today?");
    }

    #[tokio::test]
    async fn honors_retry_after_on_429() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "1")
                    .set_body_string(r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(TEXT_END_TURN))
            .mount(&server)
            .await;

        let start = std::time::Instant::now();
        let response = client_for(&server).complete(a_request()).await.unwrap();
        let elapsed = start.elapsed();

        assert_eq!(response.text(), "Hello! How can I help you today?");
        // The client waited the header's one second before retrying, rather than its
        // millisecond backoff, proof the retry-after was honored.
        assert!(
            elapsed >= Duration::from_millis(900),
            "expected to wait ~1s for retry-after, waited {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn exhausted_retries_surface_the_last_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500).set_body_string("still boom"))
            // initial attempt + 2 retries = 3 requests, all 500.
            .expect(3)
            .mount(&server)
            .await;

        let error = client_for(&server).complete(a_request()).await.unwrap_err();
        assert_eq!(error.status(), Some(500));
    }

    #[tokio::test]
    async fn does_not_retry_a_400() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad"}}"#,
            ))
            // Exactly one request: a 400 is not retryable.
            .expect(1)
            .mount(&server)
            .await;

        let error = client_for(&server).complete(a_request()).await.unwrap_err();
        assert_eq!(error.status(), Some(400));
    }

    #[tokio::test]
    async fn base_url_trailing_slash_is_tolerated() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_string(TEXT_END_TURN))
            .expect(1)
            .mount(&server)
            .await;

        let client = AnthropicClient::for_tests(format!("{}/", server.uri()), ApiKey::new("k"));
        assert!(client.complete(a_request()).await.is_ok());
    }

    #[tokio::test]
    async fn connection_failure_is_retried_then_surfaces() {
        // 127.0.0.1:1 has no listener, so reqwest yields a connection error, the one
        // transport failure that `is_retryable()` retries. The fast policy runs the two
        // retries quickly, then the last error surfaces as a Transport error (not a
        // decode/HTTP error, and never a panic).
        let client = AnthropicClient::for_tests("http://127.0.0.1:1", ApiKey::new("k"));
        let error = client.complete(a_request()).await.unwrap_err();
        assert!(
            matches!(error, ApiError::Transport(_)),
            "expected a Transport error, got {error:?}"
        );
        assert!(
            error.is_retryable(),
            "a connection failure should be retryable"
        );
    }

    #[tokio::test]
    async fn mock_model_client_proves_the_seam() {
        // The compile-visible mock stands in for the network so the loop (piece 03) can be
        // unit-tested. Here it just proves the seam: script one response, call, assert.
        let mut mock = MockModelClient::new();
        mock.expect_complete().times(1).returning(|_req| {
            Ok(MessagesResponse {
                id: "msg_mock".to_string(),
                model: "claude-opus-4-8".to_string(),
                role: Role::Assistant,
                content: vec![crate::api::types::ContentBlock::Known(
                    crate::api::types::KnownBlock::text("mocked"),
                )],
                stop_reason: None,
                stop_sequence: None,
                usage: None,
                extra: Default::default(),
            })
        });

        let client: &dyn ModelClient = &mock;
        let response = client
            .complete(MessagesRequest {
                model: "m".to_string(),
                max_tokens: 1,
                system: None,
                messages: vec![MessageParam {
                    role: Role::User,
                    content: Content::Text("hi".to_string()),
                }],
                tools: None,
            })
            .await
            .unwrap();
        assert_eq!(response.text(), "mocked");
    }
}
