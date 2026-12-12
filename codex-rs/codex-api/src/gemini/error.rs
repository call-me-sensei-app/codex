//! Google API errors as the error kinds Codex already reports.
//!
//! Google answers with `{"error": {"code", "message", "status", "details"}}` (google.rpc.Status),
//! both as an HTTP error body and, mid-stream, as an SSE chunk. Codex and its hosts classify
//! errors by kind (rate limited, overloaded, quota spent, context too long, model missing), so
//! each Google status is mapped to that kind, with the server's `RetryInfo` delay as retry advice.
//!
//! A plain 429 (throttled, not spent quota) keeps the HTTP-error form, so Codex reports it exactly
//! as it reports a Responses 429 it did not retry (`responseTooManyFailedAttempts`, status 429).
//! A host's resend logic then treats both wires alike; the wire itself retries nothing.

use crate::error::ApiError;
use codex_client::TransportError;
use codex_http_client::RetryAfter;
use http::StatusCode;
use serde_json::Value;
use std::time::Duration;

const RETRY_INFO_TYPE: &str = "type.googleapis.com/google.rpc.RetryInfo";
const QUOTA_FAILURE_TYPE: &str = "type.googleapis.com/google.rpc.QuotaFailure";

/// Maps an HTTP error from the Gemini endpoint. Errors that carry no Google error body, and
/// statuses Codex already handles itself (401/403 credential recovery, other 4xx/5xx), keep their
/// transport form.
pub(crate) fn map_http_error(error: ApiError) -> ApiError {
    let (status, url, headers, body, retry_after) = match error {
        ApiError::Transport(TransportError::Http {
            status,
            url,
            headers,
            body,
            retry_after,
        }) => (status, url, headers, body, retry_after),
        other => return other,
    };
    let google_error = body.as_deref().and_then(google_error);
    let retry_after = retry_after.or_else(|| google_error.as_ref().and_then(retry_delay));
    let message = google_error
        .as_ref()
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| body.clone().unwrap_or_default());
    match status {
        StatusCode::TOO_MANY_REQUESTS if google_error.as_ref().is_some_and(is_spent_quota) => {
            ApiError::QuotaExceeded
        }
        StatusCode::SERVICE_UNAVAILABLE => ApiError::ServerOverloaded { retry_after },
        StatusCode::NOT_FOUND if google_error.is_some() => ApiError::ModelNotFound {
            subreason: None,
            message,
            status: Some(status),
        },
        StatusCode::BAD_REQUEST if is_context_window_message(&message) => {
            ApiError::ContextWindowExceeded
        }
        _ => ApiError::Transport(TransportError::Http {
            status,
            url,
            headers,
            body,
            retry_after,
        }),
    }
}

/// Maps a Google error object received inside the SSE stream.
pub(crate) fn stream_error(error: &Value) -> ApiError {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Gemini stream error")
        .to_string();
    let retry_after = retry_delay(error);
    match error.get("status").and_then(Value::as_str) {
        Some("RESOURCE_EXHAUSTED") if is_spent_quota(error) => ApiError::QuotaExceeded,
        // The same throttle as an HTTP 429, so it is reported the same way.
        Some("RESOURCE_EXHAUSTED") => ApiError::Transport(TransportError::Http {
            status: StatusCode::TOO_MANY_REQUESTS,
            url: None,
            headers: None,
            body: Some(serde_json::json!({ "error": error }).to_string()),
            retry_after,
        }),
        Some("UNAVAILABLE") => ApiError::ServerOverloaded { retry_after },
        Some("INVALID_ARGUMENT") if is_context_window_message(&message) => {
            ApiError::ContextWindowExceeded
        }
        Some("INVALID_ARGUMENT" | "FAILED_PRECONDITION" | "PERMISSION_DENIED") => {
            ApiError::InvalidRequest { message }
        }
        Some("NOT_FOUND") => ApiError::ModelNotFound {
            subreason: None,
            message,
            status: None,
        },
        _ => ApiError::Stream(message),
    }
}

/// The `error` object of a Google error body. Some Google front ends wrap it in a one-element
/// array.
fn google_error(body: &str) -> Option<Value> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    let envelope = match parsed {
        Value::Array(mut items) if !items.is_empty() => items.swap_remove(0),
        other => other,
    };
    envelope.get("error").cloned()
}

fn details(error: &Value) -> impl Iterator<Item = &Value> {
    error
        .get("details")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// The server's `RetryInfo.retryDelay` (a protobuf Duration string such as `"7s"` or `"1.5s"`).
fn retry_delay(error: &Value) -> Option<RetryAfter> {
    let delay = details(error)
        .find(|detail| detail.get("@type").and_then(Value::as_str) == Some(RETRY_INFO_TYPE))?
        .get("retryDelay")?
        .as_str()?;
    let seconds: f64 = delay.strip_suffix('s')?.parse().ok()?;
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    RetryAfter::from_delay(Duration::from_secs_f64(seconds))
}

/// Whether the 429 is spent quota rather than a rate: every quota it names is a per-day quota, or
/// it points at the plan or billing. Retrying in seconds cannot help either, so it is reported as
/// a usage limit.
fn is_spent_quota(error: &Value) -> bool {
    let quota_ids: Vec<&str> = details(error)
        .filter(|detail| detail.get("@type").and_then(Value::as_str) == Some(QUOTA_FAILURE_TYPE))
        .flat_map(|detail| {
            detail
                .get("violations")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .filter_map(|violation| violation.get("quotaId").and_then(Value::as_str))
        .collect();
    let daily = !quota_ids.is_empty() && quota_ids.iter().all(|id| id.contains("PerDay"));
    let billing = error
        .get("message")
        .and_then(Value::as_str)
        .is_some_and(|message| message.to_ascii_lowercase().contains("billing"));
    daily || billing
}

fn is_context_window_message(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("exceeds the maximum number of tokens")
        || message.contains("input token count") && message.contains("exceeds")
}

#[cfg(test)]
#[path = "error_tests.rs"]
mod tests;
