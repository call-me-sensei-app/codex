use super::ResponsesStreamRequest;
use super::ResponsesStreamRetryState;
use super::handle_response_stream_error;
use super::log_retry;
use crate::realtime_history::RealtimeHistoryState;
use crate::session::step_context::StepContext;
use crate::session::tests::make_session_and_context;
use crate::session::tests::make_session_and_context_with_auth_and_config_and_rx;
use codex_http_client::RetryAfter;
use codex_login::CodexAuth;
use codex_protocol::error::CodexErr;
use codex_protocol::error::RetryLimitReachedError;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::StreamRetryRequest;
use codex_protocol::protocol::StreamRetryScheduledEvent;
use http::StatusCode;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing_test::internal::MockWriter;

#[tokio::test]
async fn sampling_retry_logs_stream_error_context() {
    let (_session, turn_context) = make_session_and_context().await;
    let buffer: &'static std::sync::Mutex<Vec<u8>> =
        Box::leak(Box::new(std::sync::Mutex::new(Vec::new())));
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(MockWriter::new(buffer))
        .finish();
    let _subscriber_guard = tracing::subscriber::set_default(subscriber);

    log_retry(
        ResponsesStreamRequest::Sampling,
        &turn_context,
        &CodexErr::Stream("websocket closed by server before response.completed".to_string()),
        /*retries*/ 2,
        /*max_retries*/ 5,
        Duration::from_secs(1),
    );

    let logs = String::from_utf8(
        buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
    )
    .expect("retry log should be valid utf-8");
    assert!(logs.contains("stream disconnected - retrying sampling request"));
    assert!(logs.contains(&format!("turn_id={}", turn_context.sub_id)));
    assert!(logs.contains("retries=2"));
    assert!(logs.contains("max_retries=5"));
    assert!(logs.contains(
        "sampling_error=stream disconnected before completion: websocket closed by server before response.completed"
    ));
}

/// Time spent reporting a retry must count toward the server's original deadline.
#[tokio::test]
#[expect(
    clippy::await_holding_invalid_type,
    reason = "test holds the event-delivery lock to delay notification while virtual time advances"
)]
async fn stream_retry_preserves_deadline_across_delayed_notification() {
    let (mut session, turn_context) = make_session_and_context().await;
    let step_context = StepContext::for_test(Arc::new(turn_context));
    session.realtime_history = Some(Mutex::new(RealtimeHistoryState::default()));
    let mut client_session = session.services.model_client.new_session();
    // The second retry emits a notification even when release builds hide the first.
    let mut retry_state = ResponsesStreamRetryState {
        retries: 1,
        ..Default::default()
    };

    tokio::time::pause();
    let advice = RetryAfter::from_delay(Duration::from_secs(10)).expect("retry deadline");
    tokio::time::advance(Duration::from_secs(4)).await;

    // Hold the event-delivery lock so reporting the error consumes part of the deadline.
    let history_guard = session.realtime_history.as_ref().unwrap().lock().await;
    let retry = handle_response_stream_error(
        &mut retry_state,
        /*max_retries*/ 2,
        CodexErr::InternalServerError.with_retry_after(advice),
        &mut client_session,
        &session,
        &step_context,
        ResponsesStreamRequest::Sampling,
    );
    tokio::pin!(retry);
    assert!(futures::poll!(&mut retry).is_pending());
    tokio::time::advance(Duration::from_secs(4)).await;
    drop(history_guard);

    assert!(futures::poll!(&mut retry).is_pending());
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(futures::poll!(&mut retry).is_pending());
    retry.await.expect("retry should be allowed");
    // Tokio rounds timer deadlines up to the next millisecond.
    let resumed_at = Instant::now();
    assert!(
        (advice.deadline()..=advice.deadline() + Duration::from_millis(1)).contains(&resumed_at),
        "retry resumed at {resumed_at:?}, expected {advice:?}"
    );
}

/// The retry `handle_response_stream_error` is about to wait for, as reported to the client.
async fn scheduled_retry_events(
    report: bool,
    supports_websockets: bool,
    retries: u64,
    max_retries: u64,
    err: fn() -> CodexErr,
    request: ResponsesStreamRequest,
) -> (Vec<EventMsg>, Duration) {
    let (session, turn_context, rx) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::from_api_key("Test API Key"),
        Vec::new(),
        move |config| {
            config.report_stream_retries = report;
            config.model_provider.supports_websockets = supports_websockets;
        },
    )
    .await;
    let step_context = StepContext::for_test(turn_context);
    let mut client_session = session.services.model_client.new_session();
    let mut retry_state = ResponsesStreamRetryState {
        retries,
        ..Default::default()
    };
    // Virtual time from here: waits finish at once and are measured exactly. The error's server
    // deadline is taken on the same clock.
    tokio::time::pause();
    let started = Instant::now();
    handle_response_stream_error(
        &mut retry_state,
        max_retries,
        err(),
        &mut client_session,
        &session,
        &step_context,
        request,
    )
    .await
    .expect("retry should be allowed");
    let waited = Instant::now() - started;
    tokio::time::resume();
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if matches!(
            event.msg,
            EventMsg::StreamError(_) | EventMsg::StreamRetryScheduled(_) | EventMsg::Warning(_)
        ) {
            events.push(event.msg);
        }
    }
    (events, waited)
}

fn rate_limited(seconds: u64) -> CodexErr {
    CodexErr::RetryLimit(RetryLimitReachedError {
        status: StatusCode::TOO_MANY_REQUESTS,
        request_id: None,
    })
    .with_retry_after(RetryAfter::from_delay(Duration::from_secs(seconds)).expect("deadline"))
}

/// Tokio rounds timer deadlines up to the next millisecond, and `delay_ms` drops sub-millisecond
/// parts, so the measured wait may exceed the reported delay by under two milliseconds.
fn assert_waited(waited: Duration, reported: Duration) {
    assert!(
        (reported..reported + Duration::from_millis(2)).contains(&waited),
        "waited {waited:?}, reported {reported:?}"
    );
}

fn kinds(events: &[EventMsg]) -> Vec<String> {
    events.iter().map(ToString::to_string).collect()
}

/// The first retry (which release builds report to nobody over WebSockets) is reported before
/// the wait, with the server's delay, and the wait is unchanged.
#[tokio::test]
async fn first_server_advised_retry_is_reported_before_waiting() {
    let (events, waited) = scheduled_retry_events(
        /*report*/ true,
        /*supports_websockets*/ false,
        /*retries*/ 0,
        /*max_retries*/ 5,
        || rate_limited(152),
        ResponsesStreamRequest::Sampling,
    )
    .await;
    assert_waited(waited, Duration::from_secs(152));
    assert_eq!(
        kinds(&events),
        vec!["stream_error", "stream_retry_scheduled"]
    );
    let EventMsg::StreamRetryScheduled(event) = &events[1] else {
        unreachable!("checked above");
    };
    assert_eq!(
        event,
        &StreamRetryScheduledEvent {
            attempt: 1,
            max_attempts: Some(5),
            delay_ms: 152_000,
            server_advised: true,
            http_status_code: Some(429),
            request: StreamRetryRequest::Sampling,
        }
    );
}

/// Without server advice Codex's own backoff is reported as such, for remote compaction too.
#[tokio::test]
async fn local_backoff_retry_is_reported_with_its_delay() {
    let (events, waited) = scheduled_retry_events(
        /*report*/ true,
        /*supports_websockets*/ false,
        /*retries*/ 2,
        /*max_retries*/ 4,
        || CodexErr::Stream("stream closed before response.completed".to_string()),
        ResponsesStreamRequest::RemoteCompactionV2,
    )
    .await;
    let Some(EventMsg::StreamRetryScheduled(event)) = events.last() else {
        panic!("expected a scheduled retry, got {:?}", kinds(&events));
    };
    assert_waited(waited, Duration::from_millis(event.delay_ms));
    assert_eq!(
        event,
        &StreamRetryScheduledEvent {
            attempt: 3,
            max_attempts: Some(4),
            delay_ms: event.delay_ms,
            server_advised: false,
            http_status_code: None,
            request: StreamRetryRequest::RemoteCompaction,
        }
    );
}

/// The WebSocket-to-HTTPS fallback that waits for the server's deadline is reported before that
/// wait, as the retry after the exhausted budget.
#[tokio::test]
async fn transport_fallback_wait_is_reported_before_waiting() {
    let (events, waited) = scheduled_retry_events(
        /*report*/ true,
        /*supports_websockets*/ true,
        /*retries*/ 2,
        /*max_retries*/ 2,
        || rate_limited(30),
        ResponsesStreamRequest::Sampling,
    )
    .await;
    assert_waited(waited, Duration::from_secs(30));
    assert_eq!(kinds(&events), vec!["stream_retry_scheduled", "warning"]);
    let EventMsg::StreamRetryScheduled(event) = &events[0] else {
        unreachable!("checked above");
    };
    assert_eq!(
        event,
        &StreamRetryScheduledEvent {
            attempt: 3,
            max_attempts: Some(2),
            delay_ms: 30_000,
            server_advised: true,
            http_status_code: Some(429),
            request: StreamRetryRequest::Sampling,
        }
    );
}

/// Off (the default), nothing is reported and every branch waits exactly as before.
#[tokio::test]
async fn nothing_is_reported_unless_the_config_asks() {
    let (events, waited) = scheduled_retry_events(
        /*report*/ false,
        /*supports_websockets*/ false,
        /*retries*/ 0,
        /*max_retries*/ 5,
        || rate_limited(152),
        ResponsesStreamRequest::Sampling,
    )
    .await;
    assert_waited(waited, Duration::from_secs(152));
    assert_eq!(kinds(&events), vec!["stream_error"]);

    let (events, waited) = scheduled_retry_events(
        /*report*/ false,
        /*supports_websockets*/ true,
        /*retries*/ 2,
        /*max_retries*/ 2,
        || rate_limited(30),
        ResponsesStreamRequest::Sampling,
    )
    .await;
    assert_waited(waited, Duration::from_secs(30));
    assert_eq!(kinds(&events), vec!["warning"]);
}
