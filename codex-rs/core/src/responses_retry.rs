//! Shared retry and transport fallback decisions for Responses requests.
//! Content-filter guidance is recorded for sampling requests before retry decisions.
//! Server advice controls timing without extending configured retry limits.

use std::time::Duration;

use crate::client::ModelClientSession;
use crate::context::ContentFilterGuidance;
use crate::context::ContextualUserFragment;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use codex_client::RetryOperation;
use codex_features::Feature;
use codex_http_client::RetryAfter;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::StreamRetryReason;
use codex_protocol::protocol::StreamRetryRequest;
use codex_protocol::protocol::StreamRetryScheduledEvent;
use codex_protocol::protocol::WarningEvent;
use tokio::time::Instant;
use tracing::warn;

const INITIAL_CONNECTION_RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_CONNECTION_RETRY_DELAY: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy)]
pub(crate) enum ResponsesStreamRequest {
    Sampling,
    RemoteCompactionV2,
}

pub(crate) struct ResponsesStreamRetryState {
    retries: u64,
    connection_retries: u64,
    connection_retry_delay: Duration,
}

impl Default for ResponsesStreamRetryState {
    fn default() -> Self {
        Self {
            retries: 0,
            connection_retries: 0,
            connection_retry_delay: INITIAL_CONNECTION_RETRY_DELAY,
        }
    }
}

/// Server retry advice retained after stream retries are exhausted. The turn ID
/// prevents a reused Guardian session from applying advice from an earlier review.
pub(crate) struct ExhaustedResponseRetry {
    pub(crate) turn_id: String,
    pub(crate) retry_at: Option<tokio::time::Instant>,
}

/// Returns `Ok(())` when the caller should retry the request loop, or the original error when
/// it is terminal or the retry budget is exhausted.
pub(crate) async fn handle_response_stream_error(
    retry_state: &mut ResponsesStreamRetryState,
    max_retries: u64,
    err: CodexErr,
    client_session: &mut ModelClientSession,
    sess: &Session,
    step_context: &StepContext,
    request: ResponsesStreamRequest,
) -> Result<(), CodexErr> {
    let turn_context = &step_context.turn;
    if matches!(request, ResponsesStreamRequest::Sampling)
        && matches!(err.details(), CodexErrorDetails::ContentFilter)
    {
        let model_info = &step_context.settings.model_info;
        let guidance = ContentFilterGuidance {
            text: codex_prompts::ResolvedModelMessages::from_model(model_info)
                .content_filter_guidance()
                .to_string(),
        };
        sess.record_conversation_items(
            turn_context,
            model_info,
            &[ContextualUserFragment::into(guidance)],
        )
        .await;
    }
    let operation = match request {
        ResponsesStreamRequest::Sampling => RetryOperation::Sampling,
        ResponsesStreamRequest::RemoteCompactionV2 => RetryOperation::RemoteCompactionV2,
    };
    let retry_count = retry_state.retries.saturating_add(1);
    let Some(delay) = err.retry_delay(retry_count) else {
        return Err(err);
    };
    let retry_after = err.retry_after();
    // Read before `err` is handed to the upstream notification; used only when reporting retries.
    let failure = RetryFailure::of(&err);

    if turn_context
        .config
        .features
        .enabled(Feature::UnboundedConnectionRetries)
        && matches!(request, ResponsesStreamRequest::Sampling)
        && matches!(err.details(), CodexErrorDetails::ConnectionFailed(_))
        && !turn_context.session_source.is_internal()
        && !turn_context.provider.info().is_amazon_bedrock()
    {
        let retry_delay = retry_state.connection_retry_delay;
        warn!(
            turn_id = %turn_context.sub_id,
            error = %err,
            ?retry_delay,
            "stream connection failed; waiting to retry"
        );
        sess.notify_stream_error(turn_context, "Reconnecting... waiting for network", err)
            .await;
        retry_state.connection_retries = retry_state.connection_retries.saturating_add(1);
        codex_client::record_retry!(retry_state.connection_retries, retry_delay, operation);
        // `sleep(d)` is `sleep_until(now + d)`; the deadline is taken first so that reporting the
        // retry does not add to the wait.
        let retry_at = Instant::now() + retry_delay;
        report_scheduled_retry(sess, turn_context, || {
            failure.scheduled(
                retry_state.connection_retries,
                /*max_attempts*/ None,
                retry_delay,
                /*server_advised*/ false,
                request.into(),
            )
        })
        .await;
        tokio::time::sleep_until(retry_at).await;
        retry_state.connection_retry_delay = retry_delay
            .saturating_mul(2)
            .min(MAX_CONNECTION_RETRY_DELAY);
        return Ok(());
    }

    if retry_state.retries >= max_retries
        && client_session.try_switch_fallback_transport(
            &turn_context.session_telemetry,
            turn_context.model_info(),
        )
    {
        // Changing transport must not bypass the server's retry deadline.
        let retry_at = retry_after.map(RetryAfter::deadline);
        // Reported with or without a wait (0 ms), so every re-send is counted.
        report_scheduled_retry(sess, turn_context, || {
            failure.scheduled(
                retry_count,
                Some(max_retries),
                retry_at.map_or(Duration::ZERO, |retry_at| {
                    retry_at.saturating_duration_since(Instant::now())
                }),
                retry_after.is_some(),
                request.into(),
            )
        })
        .await;
        if let Some(retry_at) = retry_at {
            tokio::time::sleep_until(retry_at).await;
        }
        sess.send_event(
            turn_context,
            EventMsg::Warning(WarningEvent {
                message: format!("Falling back from WebSockets to HTTPS transport. {err:#}"),
            }),
        )
        .await;
        retry_state.retries = 0;
        return Ok(());
    }

    if retry_state.retries < max_retries {
        retry_state.retries = retry_count;
        log_retry(request, turn_context, &err, retry_count, max_retries, delay);

        // In release builds, hide the first websocket retry notification to reduce noisy
        // transient reconnect messages. In debug builds, keep full visibility for diagnosis.
        let report_error = retry_count > 1
            || cfg!(debug_assertions)
            || !sess.services.model_client.responses_websocket_enabled();
        if report_error {
            // Surface retry information to any UI/front-end so the user understands what is
            // happening instead of staring at a seemingly frozen screen.
            sess.notify_stream_error(
                turn_context,
                format!("Reconnecting... {retry_count}/{max_retries}"),
                err,
            )
            .await;
        }
        // Use one clock sample so local backoff telemetry retains the selected delay.
        let now = Instant::now();
        let retry_at = retry_after.map(RetryAfter::deadline).unwrap_or(now + delay);
        let delay = retry_at.saturating_duration_since(now);
        codex_client::record_retry!(retry_count, delay, operation);
        report_scheduled_retry(sess, turn_context, || {
            failure.scheduled(
                retry_count,
                Some(max_retries),
                delay,
                retry_after.is_some(),
                request.into(),
            )
        })
        .await;
        tokio::time::sleep_until(retry_at).await;
        return Ok(());
    }

    sess.services
        .thread_extension_data
        .insert(ExhaustedResponseRetry {
            turn_id: turn_context.sub_id.clone(),
            retry_at: retry_after.map(RetryAfter::deadline),
        });
    Err(err)
}

impl From<ResponsesStreamRequest> for StreamRetryRequest {
    fn from(request: ResponsesStreamRequest) -> Self {
        match request {
            ResponsesStreamRequest::Sampling => Self::Sampling,
            ResponsesStreamRequest::RemoteCompactionV2 => Self::RemoteCompaction,
        }
    }
}

/// What a reported retry says about the failure it follows, read from the error before the
/// error is passed on.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RetryFailure {
    reason: StreamRetryReason,
    http_status_code: Option<u16>,
}

impl RetryFailure {
    pub(crate) fn of(err: &CodexErr) -> Self {
        let http_status_code = err.http_status_code_value();
        // A retained status decides the kind; otherwise the error's own kind does.
        let reason = match http_status_code {
            Some(429) => StreamRetryReason::RateLimited,
            Some(500..=599) => StreamRetryReason::ServerError,
            Some(_) => StreamRetryReason::HttpError,
            None => match err.details() {
                CodexErrorDetails::RateLimitExceeded(_) => StreamRetryReason::RateLimited,
                CodexErrorDetails::ServerOverloaded => StreamRetryReason::ServerOverloaded,
                CodexErrorDetails::InternalServerError => StreamRetryReason::ServerError,
                CodexErrorDetails::ConnectionFailed(_) | CodexErrorDetails::Io(_) => {
                    StreamRetryReason::Connection
                }
                CodexErrorDetails::Stream(..) | CodexErrorDetails::ResponseStreamFailed(_) => {
                    StreamRetryReason::Stream
                }
                CodexErrorDetails::Timeout | CodexErrorDetails::RequestTimeout => {
                    StreamRetryReason::Timeout
                }
                CodexErrorDetails::ContentFilter => StreamRetryReason::ContentFilter,
                _ => StreamRetryReason::Other,
            },
        };
        Self {
            reason,
            http_status_code,
        }
    }

    pub(crate) fn scheduled(
        self,
        attempt: u64,
        max_attempts: Option<u64>,
        delay: Duration,
        server_advised: bool,
        request: StreamRetryRequest,
    ) -> StreamRetryScheduledEvent {
        StreamRetryScheduledEvent {
            attempt,
            max_attempts,
            delay_ms: u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            server_advised,
            reason: self.reason,
            http_status_code: self.http_status_code,
            request,
        }
    }
}

/// Tells the client a retry is scheduled, before the wait, when the config asks for it
/// (`report_stream_retries`); otherwise does nothing, not even building the event. Callers fix
/// the wait's deadline before this, so the request is re-sent at that deadline, or once the
/// event is emitted if that takes longer (`send_event` also appends it to the rollout).
pub(crate) async fn report_scheduled_retry(
    sess: &Session,
    turn_context: &TurnContext,
    event: impl FnOnce() -> StreamRetryScheduledEvent,
) {
    if turn_context.config.report_stream_retries {
        sess.send_event(turn_context, EventMsg::StreamRetryScheduled(event()))
            .await;
    }
}

fn log_retry(
    request: ResponsesStreamRequest,
    turn_context: &TurnContext,
    err: &CodexErr,
    retries: u64,
    max_retries: u64,
    delay: Duration,
) {
    match request {
        ResponsesStreamRequest::Sampling => {
            warn!(
                turn_id = %turn_context.sub_id,
                retries,
                max_retries,
                sampling_error = %err,
                "stream disconnected - retrying sampling request ({retries}/{max_retries} in {delay:?})...",
            );
        }
        ResponsesStreamRequest::RemoteCompactionV2 => {
            warn!(
                turn_id = %turn_context.sub_id,
                retries,
                max_retries,
                compact_error = %err,
                "remote compaction v2 stream failed; retrying request after delay"
            );
        }
    }
}

#[cfg(test)]
#[path = "responses_retry_tests.rs"]
mod tests;
