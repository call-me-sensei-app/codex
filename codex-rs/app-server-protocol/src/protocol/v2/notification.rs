use super::TurnError;
use crate::JsonSchema;
use crate::RequestId;
use crate::TS;
use serde::Deserialize;
use serde::Serialize;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct AuthRecoveryNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub provider: String,
    pub message: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct DeprecationNoticeNotification {
    /// Concise summary of what is deprecated.
    pub summary: String,
    /// Optional extra guidance, such as migration steps or rationale.
    pub details: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct WarningNotification {
    /// Optional thread target when the warning applies to a specific thread.
    pub thread_id: Option<String>,
    /// Concise warning message for the user.
    pub message: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct GuardianWarningNotification {
    /// Thread target for the guardian warning.
    pub thread_id: String,
    /// Concise guardian warning message for the user.
    pub message: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct StrictReviewRequiredNotification {
    pub thread_id: String,
    pub turn_id: String,
    /// Unix timestamp (in milliseconds) when this review started.
    #[ts(type = "number")]
    pub started_at_ms: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ErrorNotification {
    pub error: TurnError,
    // Set to true if the error is transient and the app-server process will automatically retry.
    // If true, this will not interrupt a turn.
    pub will_retry: bool,
    pub thread_id: String,
    pub turn_id: String,
}

/// The model request a scheduled retry re-sends.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case", export_to = "v2/")]
pub enum TurnRetryRequest {
    /// The turn's sampling request.
    Sampling,
    /// A remote compaction request.
    RemoteCompaction,
    /// A local compaction (summarization) request.
    LocalCompaction,
}

/// The kind of failure a retry follows, from the error Codex holds for it.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case", export_to = "v2/")]
pub enum TurnRetryReason {
    /// The server rate-limited the request (HTTP 429, or an in-stream rate-limit error).
    RateLimited,
    /// The server reported it is overloaded.
    ServerOverloaded,
    /// The server failed (HTTP 5xx, or an internal-server error).
    ServerError,
    /// Another HTTP status.
    HttpError,
    /// The connection could not be made or was lost before a response.
    Connection,
    /// The response stream failed or ended early.
    Stream,
    /// The request or the stream timed out.
    Timeout,
    /// The response was stopped by a content filter.
    ContentFilter,
    /// Any other retryable failure.
    Other,
}

/// EXPERIMENTAL - Codex is about to wait `delayMs` and then re-send a model request that failed.
/// Sent before the wait, for every retry the turn's retry loops schedule (including the first,
/// which the `error` notification with `willRetry: true` does not always report), only when the
/// thread's config has `report_stream_retries = true`. The wait can end early (a steer or an
/// interrupt cancels it), so treat any later notification for the turn (a delta, an item,
/// `turn/completed`, another `turn/retryScheduled`) as the end of the wait.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnRetryScheduledNotification {
    pub thread_id: String,
    pub turn_id: String,
    /// Which retry this is, counted from 1 within its budget. The WebSocket-to-HTTPS fallback
    /// retry, which follows an exhausted budget and starts a fresh one, is `maxAttempts + 1`.
    #[ts(type = "number")]
    pub attempt: u64,
    /// The retry budget `attempt` counts against; null for retries without a limit (lost
    /// connections retried until the network returns).
    #[ts(type = "number | null")]
    pub max_attempts: Option<u64>,
    /// How long Codex waits before re-sending the request, in milliseconds (0 when it re-sends at
    /// once).
    #[ts(type = "number")]
    pub delay_ms: u64,
    /// Whether the delay is the server's advice (`Retry-After` or an equivalent) rather than
    /// Codex's own backoff.
    pub server_advised: bool,
    /// The kind of failure the retry follows.
    pub reason: TurnRetryReason,
    /// The failure's HTTP status, when Codex's error retained it (some errors keep only their
    /// kind, e.g. a 500 is `server_error` with no status).
    pub http_status_code: Option<u16>,
    /// The request that will be re-sent.
    pub request: TurnRetryRequest,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ServerRequestResolvedNotification {
    pub thread_id: String,
    pub request_id: RequestId,
}
