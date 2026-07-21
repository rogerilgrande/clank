//! The error taxonomy for the Messages API boundary.
//!
//! [`ApiError`] is the single `thiserror` enum every call through
//! [`crate::api::client::ModelClient`] can fail with. Like the other subsystem errors in
//! the crate it offers a hand-written [`ApiError::help`] hint (surfaced by
//! [`crate::errors::display_error`]) and classifies itself for the client's retry loop via
//! [`ApiError::is_retryable`].
//!
//! On a non-2xx response the API returns an error *envelope*
//! (`{"type":"error","error":{"type","message"},"request_id"}`); [`ApiError::from_error_body`]
//! folds it into an [`ApiError::Http`], falling back to the raw body when the envelope
//! does not parse so a proxy's HTML error page still yields a legible error.

use std::time::Duration;

use serde::Deserialize;
use thiserror::Error;

/// The maximum number of bytes of an unparseable error body to keep in the message, so a
/// large or hostile error page cannot bloat an error or a log line.
const MAX_ERROR_BODY: usize = 500;

/// A failure talking to the Messages API.
#[derive(Debug, Error)]
pub enum ApiError {
    /// The API returned a non-2xx status. `message` and `error_type` come from the error
    /// envelope when it parsed, or the raw body otherwise.
    #[error("Messages API returned HTTP {status}: {message}")]
    Http {
        /// The HTTP status code.
        status: u16,
        /// The envelope's `error.type` (e.g. `authentication_error`), if it parsed.
        error_type: Option<String>,
        /// The human-readable error message.
        message: String,
        /// The API's request id, for support/debugging, if present.
        request_id: Option<String>,
        /// The server-suggested delay before retrying, parsed from a `retry-after`
        /// header. Read only by the client's retry loop; ignored on display.
        retry_after: Option<Duration>,
    },

    /// The request never completed: connection failure, timeout, TLS error, etc.
    #[error("could not reach the Messages API")]
    Transport(#[from] reqwest::Error),

    /// A 2xx response body could not be decoded into a [`crate::api::types::MessagesResponse`].
    #[error("could not decode the Messages API response: {message}")]
    Decode {
        /// The decoder's error, rendered.
        message: String,
    },
}

impl ApiError {
    /// Build an [`ApiError::Http`] from a non-2xx response, parsing the error envelope
    /// when possible and falling back to the (truncated) raw body otherwise.
    ///
    /// `request_id` and `retry_after` are the values the client read from the response
    /// headers; an envelope-supplied `request_id` takes precedence over the header.
    pub fn from_error_body(
        status: u16,
        body: &str,
        request_id: Option<String>,
        retry_after: Option<Duration>,
    ) -> Self {
        match serde_json::from_str::<ErrorEnvelope>(body) {
            Ok(envelope) => ApiError::Http {
                status,
                error_type: Some(envelope.error.error_type),
                message: envelope.error.message,
                request_id: envelope.request_id.or(request_id),
                retry_after,
            },
            Err(_) => ApiError::Http {
                status,
                error_type: None,
                message: truncated(body),
                request_id,
                retry_after,
            },
        }
    }

    /// Build an [`ApiError::Decode`] from a decode failure on a 2xx body.
    pub fn decode(error: serde_json::Error) -> Self {
        ApiError::Decode {
            message: error.to_string(),
        }
    }

    /// The HTTP status, for [`ApiError::Http`] only.
    pub fn status(&self) -> Option<u16> {
        match self {
            ApiError::Http { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// The server-suggested retry delay, if this error carried a `retry-after`.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            ApiError::Http { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    /// Whether the client should retry this error.
    ///
    /// Retries cover the transient failures: HTTP 429 (rate limited), 500 (server error),
    /// 529 (overloaded), and connection-level transport failures. Timeouts are
    /// deliberately *not* retried: the request timeout is 600s, and retrying a genuine
    /// timeout would triple the worst-case latency. Other 4xx are caller errors and never
    /// retried.
    pub fn is_retryable(&self) -> bool {
        match self {
            ApiError::Http { status, .. } => matches!(status, 429 | 500 | 529),
            ApiError::Transport(error) => error.is_connect(),
            ApiError::Decode { .. } => false,
        }
    }

    /// A one-line, actionable hint for fixing this error, or `None`.
    pub fn help(&self) -> Option<String> {
        match self {
            ApiError::Http { status, .. } => match status {
                401 => Some("authentication failed: check ANTHROPIC_API_KEY".to_string()),
                404 => Some(
                    "not found: check the model id (CLANK_MODEL) and base URL (ANTHROPIC_BASE_URL)"
                        .to_string(),
                ),
                429 | 529 => Some(
                    "the API is rate-limited or overloaded; clank retried automatically, try again shortly"
                        .to_string(),
                ),
                400 => Some(
                    "the request was malformed: this is likely a bug in clank; please report it"
                        .to_string(),
                ),
                _ => None,
            },
            ApiError::Transport(_) => {
                Some("could not reach the API: check ANTHROPIC_BASE_URL and your network".to_string())
            }
            ApiError::Decode { .. } => Some(
                "the endpoint returned a response clank could not parse; is ANTHROPIC_BASE_URL an Anthropic-compatible API?"
                    .to_string(),
            ),
        }
    }
}

/// Truncate a raw error body to [`MAX_ERROR_BODY`] bytes on a char boundary, marking it.
fn truncated(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.len() <= MAX_ERROR_BODY {
        return trimmed.to_string();
    }
    let mut end = MAX_ERROR_BODY;
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [truncated]", &trimmed[..end])
}

/// The Messages API error envelope, parsed only to lift out its fields.
#[derive(Debug, Deserialize)]
struct ErrorEnvelope {
    error: ErrorDetail,
    #[serde(default)]
    request_id: Option<String>,
}

/// The `error` object inside an [`ErrorEnvelope`].
#[derive(Debug, Deserialize)]
struct ErrorDetail {
    #[serde(rename = "type")]
    error_type: String,
    message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    const ERROR_ENVELOPE: &str = include_str!("../../test-fixtures/api/error_401.json");

    #[test]
    fn parses_the_error_envelope() {
        let error = ApiError::from_error_body(401, ERROR_ENVELOPE, None, None);
        match error {
            ApiError::Http {
                status,
                error_type,
                message,
                request_id,
                ..
            } => {
                assert_eq!(status, 401);
                assert_eq!(error_type.as_deref(), Some("authentication_error"));
                assert_eq!(message, "invalid x-api-key");
                assert_eq!(request_id.as_deref(), Some("req_011CABCDEF"));
            }
            other => panic!("expected Http, got {other:?}"),
        }
    }

    #[test]
    fn header_request_id_is_a_fallback_when_the_envelope_lacks_one() {
        let body = r#"{"type":"error","error":{"type":"overloaded_error","message":"overloaded"}}"#;
        let error = ApiError::from_error_body(529, body, Some("req_from_header".to_string()), None);
        assert!(matches!(
            error,
            ApiError::Http { request_id: Some(id), .. } if id == "req_from_header"
        ));
    }

    #[test]
    fn non_json_error_body_still_yields_http() {
        let error = ApiError::from_error_body(502, "<html>bad gateway</html>", None, None);
        match error {
            ApiError::Http {
                status,
                error_type,
                message,
                ..
            } => {
                assert_eq!(status, 502);
                assert_eq!(error_type, None);
                assert!(message.contains("bad gateway"));
            }
            other => panic!("expected Http, got {other:?}"),
        }
    }

    #[test]
    fn long_error_body_is_truncated() {
        let body = "x".repeat(MAX_ERROR_BODY * 2);
        let error = ApiError::from_error_body(500, &body, None, None);
        let ApiError::Http { message, .. } = error else {
            panic!("expected Http");
        };
        assert!(message.ends_with("… [truncated]"));
        assert!(message.len() < body.len());
    }

    #[test]
    fn help_hints_are_status_appropriate() {
        let hint = |status| {
            ApiError::Http {
                status,
                error_type: None,
                message: String::new(),
                request_id: None,
                retry_after: None,
            }
            .help()
            .unwrap_or_default()
        };
        assert!(hint(401).contains("ANTHROPIC_API_KEY"));
        assert!(hint(404).contains("base URL"));
        assert!(hint(429).contains("retried"));
        assert!(hint(529).contains("retried"));
        assert!(hint(400).contains("bug"));
        assert!(hint(418).is_empty());
    }

    #[test]
    fn retryable_classification() {
        let http = |status| ApiError::Http {
            status,
            error_type: None,
            message: String::new(),
            request_id: None,
            retry_after: None,
        };
        assert!(http(429).is_retryable());
        assert!(http(500).is_retryable());
        assert!(http(529).is_retryable());
        assert!(!http(400).is_retryable());
        assert!(!http(401).is_retryable());
        assert!(!http(404).is_retryable());
        assert!(!ApiError::decode(serde_json::from_str::<i32>("nope").unwrap_err()).is_retryable());
    }

    #[test]
    fn retry_after_is_readable_only_from_http() {
        let with = ApiError::Http {
            status: 429,
            error_type: None,
            message: String::new(),
            request_id: None,
            retry_after: Some(Duration::from_secs(3)),
        };
        assert_eq!(with.retry_after(), Some(Duration::from_secs(3)));
        assert_eq!(
            ApiError::decode(serde_json::from_str::<i32>("nope").unwrap_err()).retry_after(),
            None
        );
    }
}
