use super::ResponsesStreamRequest;
use super::ResponsesStreamRetryState;
use super::RetryFailure;
use super::handle_response_stream_error;
use super::log_retry;
use crate::config::Config;
use crate::realtime_history::RealtimeHistoryState;
use crate::session::step_context::StepContext;
use crate::session::tests::make_session_and_context;
use crate::session::tests::make_session_and_context_with_auth_and_config_and_rx;
use codex_features::Feature;
use codex_http_client::HttpError;
use codex_http_client::RetryAfter;
use codex_login::CodexAuth;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::ConnectionFailedError;
use codex_protocol::error::RetryLimitReachedError;
use codex_protocol::error::UnexpectedResponseError;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::StreamRetryReason;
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

/// One call of `handle_response_stream_error` as the client saw it.
struct Handled {
    /// The retry-related events, in order.
    events: Vec<EventMsg>,
    /// The `StreamRetryScheduled` events already sent when the handler first had nothing left to
    /// do but wait, with virtual time not yet advanced.
    reported_before_waiting: usize,
    /// Virtual time the call took.
    waited: Duration,
}

/// Runs the handler on virtual time for an error made after the clock is paused (so a server
/// deadline is measured on the same clock), polling it until it is waiting before time moves.
async fn handle(
    configure: impl FnOnce(&mut Config),
    retries: u64,
    max_retries: u64,
    err: fn() -> CodexErr,
    request: ResponsesStreamRequest,
) -> Handled {
    let (session, turn_context, rx) = make_session_and_context_with_auth_and_config_and_rx(
        CodexAuth::from_api_key("Test API Key"),
        Vec::new(),
        configure,
    )
    .await;
    let step_context = StepContext::for_test(turn_context);
    let mut client_session = session.services.model_client.new_session();
    let mut retry_state = ResponsesStreamRetryState {
        retries,
        ..Default::default()
    };
    tokio::time::pause();
    let started = Instant::now();
    let retry = handle_response_stream_error(
        &mut retry_state,
        max_retries,
        err(),
        &mut client_session,
        &session,
        &step_context,
        request,
    );
    tokio::pin!(retry);
    // Polling never advances paused time, so after these polls the handler is either finished
    // with a zero wait or parked on its timer, and nothing it sends later is counted here.
    let mut finished = None;
    for _ in 0..32 {
        if let std::task::Poll::Ready(result) = futures::poll!(&mut retry) {
            finished = Some(result);
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(Instant::now(), started, "virtual time moved while polling");
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event.msg);
    }
    let reported_before_waiting = events
        .iter()
        .filter(|event| matches!(event, EventMsg::StreamRetryScheduled(_)))
        .count();
    match finished {
        Some(result) => result,
        None => retry.await,
    }
    .expect("retry should be allowed");
    let waited = Instant::now() - started;
    tokio::time::resume();
    while let Ok(event) = rx.try_recv() {
        events.push(event.msg);
    }
    events.retain(|event| {
        matches!(
            event,
            EventMsg::StreamError(_) | EventMsg::StreamRetryScheduled(_) | EventMsg::Warning(_)
        )
    });
    Handled {
        events,
        reported_before_waiting,
        waited,
    }
}

fn reporting(report: bool, supports_websockets: bool) -> impl FnOnce(&mut Config) {
    move |config| {
        config.report_stream_retries = report;
        config.model_provider.supports_websockets = supports_websockets;
    }
}

fn rate_limited(seconds: u64) -> CodexErr {
    CodexErr::RetryLimit(RetryLimitReachedError {
        status: StatusCode::TOO_MANY_REQUESTS,
        request_id: None,
    })
    .with_retry_after(RetryAfter::from_delay(Duration::from_secs(seconds)).expect("deadline"))
}

fn connection_failed() -> CodexErr {
    CodexErr::ConnectionFailed(ConnectionFailedError {
        source: HttpError::TooManyRedirects,
    })
}

fn kinds(events: &[EventMsg]) -> Vec<String> {
    events.iter().map(ToString::to_string).collect()
}

/// Tokio rounds timer deadlines up to the next millisecond, and `delay_ms` drops sub-millisecond
/// parts, so the measured wait may exceed the reported delay by under two milliseconds.
fn assert_waited(waited: Duration, reported: Duration) {
    assert!(
        (reported..reported + Duration::from_millis(2)).contains(&waited),
        "waited {waited:?}, reported {reported:?}"
    );
}

fn only_scheduled(handled: &Handled) -> &StreamRetryScheduledEvent {
    let scheduled = handled
        .events
        .iter()
        .filter_map(|event| match event {
            EventMsg::StreamRetryScheduled(event) => Some(event),
            _ => None,
        })
        .collect::<Vec<_>>();
    let [event] = scheduled.as_slice() else {
        panic!(
            "expected one scheduled retry, got {:?}",
            kinds(&handled.events)
        );
    };
    assert_eq!(
        handled.reported_before_waiting, 1,
        "reported before the wait"
    );
    event
}

/// The first retry is reported before the wait, with the server's delay, and the wait is the
/// server's.
#[tokio::test]
async fn first_server_advised_retry_is_reported_before_waiting() {
    let handled = handle(
        reporting(/*report*/ true, /*supports_websockets*/ false),
        /*retries*/ 0,
        /*max_retries*/ 5,
        || rate_limited(152),
        ResponsesStreamRequest::Sampling,
    )
    .await;
    assert_waited(handled.waited, Duration::from_secs(152));
    assert_eq!(
        kinds(&handled.events),
        vec!["stream_error", "stream_retry_scheduled"]
    );
    assert_eq!(
        only_scheduled(&handled),
        &StreamRetryScheduledEvent {
            attempt: 1,
            max_attempts: Some(5),
            delay_ms: 152_000,
            server_advised: true,
            reason: StreamRetryReason::RateLimited,
            http_status_code: Some(429),
            request: StreamRetryRequest::Sampling,
        }
    );
}

/// With WebSockets on, the first retry is reported too. (Release builds then suppress the
/// upstream `stream_error`; tests run with debug assertions, which always send it, so that
/// suppression itself cannot be exercised here.)
#[tokio::test]
async fn first_retry_over_websockets_is_reported() {
    let handled = handle(
        reporting(/*report*/ true, /*supports_websockets*/ true),
        /*retries*/ 0,
        /*max_retries*/ 5,
        || rate_limited(7),
        ResponsesStreamRequest::Sampling,
    )
    .await;
    assert_waited(handled.waited, Duration::from_secs(7));
    let event = only_scheduled(&handled);
    assert_eq!((event.attempt, event.delay_ms), (1, 7_000));
}

/// Without server advice Codex's own backoff is reported as such, for remote compaction too.
#[tokio::test]
async fn local_backoff_retry_is_reported_with_its_delay() {
    let handled = handle(
        reporting(/*report*/ true, /*supports_websockets*/ false),
        /*retries*/ 2,
        /*max_retries*/ 4,
        || CodexErr::Stream("stream closed before response.completed".to_string()),
        ResponsesStreamRequest::RemoteCompactionV2,
    )
    .await;
    let event = only_scheduled(&handled);
    assert_waited(handled.waited, Duration::from_millis(event.delay_ms));
    assert_eq!(
        event,
        &StreamRetryScheduledEvent {
            attempt: 3,
            max_attempts: Some(4),
            delay_ms: event.delay_ms,
            server_advised: false,
            reason: StreamRetryReason::Stream,
            http_status_code: None,
            request: StreamRetryRequest::RemoteCompaction,
        }
    );
}

/// The WebSocket-to-HTTPS fallback is reported as the retry after the exhausted budget: before
/// it waits for the server's deadline, or with no wait when there is none.
#[tokio::test]
async fn transport_fallback_is_reported_with_or_without_a_wait() {
    let handled = handle(
        reporting(/*report*/ true, /*supports_websockets*/ true),
        /*retries*/ 2,
        /*max_retries*/ 2,
        || rate_limited(30),
        ResponsesStreamRequest::Sampling,
    )
    .await;
    assert_waited(handled.waited, Duration::from_secs(30));
    assert_eq!(
        kinds(&handled.events),
        vec!["stream_retry_scheduled", "warning"]
    );
    assert_eq!(
        only_scheduled(&handled),
        &StreamRetryScheduledEvent {
            attempt: 3,
            max_attempts: Some(2),
            delay_ms: 30_000,
            server_advised: true,
            reason: StreamRetryReason::RateLimited,
            http_status_code: Some(429),
            request: StreamRetryRequest::Sampling,
        }
    );

    let handled = handle(
        reporting(/*report*/ true, /*supports_websockets*/ true),
        /*retries*/ 2,
        /*max_retries*/ 2,
        || CodexErr::Stream("websocket closed".to_string()),
        ResponsesStreamRequest::Sampling,
    )
    .await;
    assert_eq!(handled.waited, Duration::ZERO);
    assert_eq!(
        only_scheduled(&handled),
        &StreamRetryScheduledEvent {
            attempt: 3,
            max_attempts: Some(2),
            delay_ms: 0,
            server_advised: false,
            reason: StreamRetryReason::Stream,
            http_status_code: None,
            request: StreamRetryRequest::Sampling,
        }
    );
}

/// The unbounded connection retries are reported with no budget and Codex's own delay.
#[tokio::test]
async fn connection_retry_is_reported_without_a_budget() {
    let unbounded = |report: bool| {
        move |config: &mut Config| {
            config.report_stream_retries = report;
            config
                .features
                .enable(Feature::UnboundedConnectionRetries)
                .expect("unbounded connection retries should be enabled");
        }
    };
    let handled = handle(
        unbounded(/*report*/ true),
        /*retries*/ 0,
        /*max_retries*/ 5,
        connection_failed,
        ResponsesStreamRequest::Sampling,
    )
    .await;
    assert_waited(handled.waited, Duration::from_secs(5));
    assert_eq!(
        kinds(&handled.events),
        vec!["stream_error", "stream_retry_scheduled"]
    );
    assert_eq!(
        only_scheduled(&handled),
        &StreamRetryScheduledEvent {
            attempt: 1,
            max_attempts: None,
            delay_ms: 5_000,
            server_advised: false,
            reason: StreamRetryReason::Connection,
            http_status_code: None,
            request: StreamRetryRequest::Sampling,
        }
    );

    let handled = handle(
        unbounded(/*report*/ false),
        /*retries*/ 0,
        /*max_retries*/ 5,
        connection_failed,
        ResponsesStreamRequest::Sampling,
    )
    .await;
    assert_waited(handled.waited, Duration::from_secs(5));
    assert_eq!(kinds(&handled.events), vec!["stream_error"]);
}

/// Off (the default), nothing is reported and every branch waits exactly as before.
#[tokio::test]
async fn nothing_is_reported_unless_the_config_asks() {
    let handled = handle(
        reporting(/*report*/ false, /*supports_websockets*/ false),
        /*retries*/ 0,
        /*max_retries*/ 5,
        || rate_limited(152),
        ResponsesStreamRequest::Sampling,
    )
    .await;
    assert_waited(handled.waited, Duration::from_secs(152));
    assert_eq!(kinds(&handled.events), vec!["stream_error"]);

    let handled = handle(
        reporting(/*report*/ false, /*supports_websockets*/ true),
        /*retries*/ 2,
        /*max_retries*/ 2,
        || rate_limited(30),
        ResponsesStreamRequest::Sampling,
    )
    .await;
    assert_waited(handled.waited, Duration::from_secs(30));
    assert_eq!(kinds(&handled.events), vec!["warning"]);
}

/// The reason comes from the error's kind for any error; a status the error retained decides
/// it first.
#[test]
fn retry_reason_follows_the_error_kind() {
    let status = |status: StatusCode| {
        CodexErr::UnexpectedStatus(UnexpectedResponseError {
            status,
            body: String::new(),
            user_message: None,
            url: None,
            cf_ray: None,
            request_id: None,
            identity_authorization_error: None,
            identity_error_code: None,
        })
    };
    let cases = [
        (rate_limited(1), StreamRetryReason::RateLimited, Some(429)),
        (
            CodexErr::new(CodexErrorDetails::RateLimitExceeded(
                "slow down".to_string(),
            )),
            StreamRetryReason::RateLimited,
            None,
        ),
        (
            CodexErr::ServerOverloaded,
            StreamRetryReason::ServerOverloaded,
            None,
        ),
        (
            CodexErr::InternalServerError,
            StreamRetryReason::ServerError,
            None,
        ),
        (
            status(StatusCode::BAD_GATEWAY),
            StreamRetryReason::ServerError,
            Some(502),
        ),
        (
            status(StatusCode::TOO_MANY_REQUESTS),
            StreamRetryReason::RateLimited,
            Some(429),
        ),
        (
            status(StatusCode::CONFLICT),
            StreamRetryReason::HttpError,
            Some(409),
        ),
        (connection_failed(), StreamRetryReason::Connection, None),
        (
            CodexErr::Io(std::io::Error::other("reset")),
            StreamRetryReason::Connection,
            None,
        ),
        (
            CodexErr::Stream("closed".to_string()),
            StreamRetryReason::Stream,
            None,
        ),
        (
            CodexErr::new(CodexErrorDetails::Timeout),
            StreamRetryReason::Timeout,
            None,
        ),
        (CodexErr::RequestTimeout, StreamRetryReason::Timeout, None),
        (
            CodexErr::new(CodexErrorDetails::ContentFilter),
            StreamRetryReason::ContentFilter,
            None,
        ),
        (CodexErr::InternalAgentDied, StreamRetryReason::Other, None),
    ];
    for (err, reason, http_status_code) in cases {
        let event = RetryFailure::of(&err).scheduled(
            1,
            Some(1),
            Duration::ZERO,
            /*server_advised*/ false,
            StreamRetryRequest::Sampling,
        );
        assert_eq!(
            (event.reason, event.http_status_code),
            (reason, http_status_code),
            "{err:?}"
        );
    }
}
