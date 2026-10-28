//! With `report_stream_retries` on, every retry Codex schedules for a failed Responses request is
//! reported (`StreamRetryScheduled`) before Codex waits, with the attempt, the delay, whether the
//! server advised it and the failure's HTTP status. Off (the default), the event stream is what it
//! was.

use std::time::Duration;

use anyhow::Result;
use codex_history::RolloutItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::StreamRetryRequest;
use codex_protocol::protocol::StreamRetryScheduledEvent;
use codex_protocol::turn_input::TurnInputRequest;
use codex_protocol::user_input::UserInput;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::json;
use wiremock::ResponseTemplate;

/// What a turn that first fails with `failure` and then succeeds showed the client.
struct Observed {
    /// Every event kind until the turn completed, in order.
    kinds: Vec<String>,
    /// Each scheduled retry, with the number of requests the server had seen when it arrived.
    retries: Vec<(StreamRetryScheduledEvent, usize)>,
    requests: usize,
    /// The scheduled retries the thread's rollout file recorded.
    persisted: Vec<StreamRetryScheduledEvent>,
}

async fn fail_once_then_succeed(failure: ResponseTemplate, report: bool) -> Result<Observed> {
    let server = responses::start_mock_server().await;
    let response_mock = responses::mount_response_sequence(
        &server,
        vec![
            failure,
            responses::sse_response(responses::sse(vec![
                responses::ev_response_created("recovered"),
                responses::ev_assistant_message("msg-1", "done"),
                responses::ev_completed("recovered"),
            ])),
        ],
    )
    .await;
    let test = test_codex()
        .with_config(move |config| {
            config.report_stream_retries = report;
            // Leave the retry to the stream loop, as 429s always are (HTTP retries skip 429).
            config.model_provider.request_max_retries = Some(0);
            config.model_provider.stream_max_retries = Some(2);
        })
        .build_with_auto_env(&server)
        .await?;

    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "hello".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let mut observed = Observed {
        kinds: Vec::new(),
        retries: Vec::new(),
        requests: 0,
        persisted: Vec::new(),
    };
    loop {
        let event = wait_for_event(&test.codex, |_| true).await;
        observed.kinds.push(event.to_string());
        match event {
            EventMsg::StreamRetryScheduled(event) => {
                observed
                    .retries
                    .push((event, response_mock.requests().len()));
            }
            EventMsg::Error(error) => panic!("unexpected terminal error: {error:?}"),
            EventMsg::TurnComplete(completed) => {
                assert_eq!(completed.error, None, "turn should complete successfully");
                break;
            }
            _ => {}
        }
    }
    observed.requests = response_mock.requests().len();
    test.codex.flush_rollout().await?;
    observed.persisted = std::fs::read_to_string(test.codex.rollout_path().expect("rollout path"))?
        .lines()
        .filter_map(|line| codex_rollout::parse_rollout_line(line).ok())
        .filter_map(|line| match line.item {
            RolloutItem::EventMsg(EventMsg::StreamRetryScheduled(event)) => Some(event),
            _ => None,
        })
        .collect();
    Ok(observed)
}

fn rate_limited() -> ResponseTemplate {
    ResponseTemplate::new(429)
        .insert_header("Retry-After", "1")
        .set_body_json(json!({ "error": { "code": "rate_limit_exceeded" } }))
}

/// A 429 with `Retry-After: 1` is reported once, as attempt 1 with the server's delay, before the
/// retry is sent; the retry then succeeds.
#[tokio::test(flavor = "current_thread")]
async fn rate_limited_request_reports_its_scheduled_retry_before_waiting() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let observed = fail_once_then_succeed(rate_limited(), /*report*/ true).await?;
    assert_eq!(observed.requests, 2);
    let [(event, requests_seen)] = observed.retries.as_slice() else {
        panic!("expected one scheduled retry, got {:?}", observed.retries);
    };
    assert_eq!(*requests_seen, 1, "reported before the retry was sent");
    // The delay is what is left of the server's second when Codex starts waiting.
    assert!(
        (500..=1_000).contains(&event.delay_ms),
        "delay {} ms",
        event.delay_ms
    );
    assert_eq!(
        event,
        &StreamRetryScheduledEvent {
            attempt: 1,
            max_attempts: Some(2),
            delay_ms: event.delay_ms,
            server_advised: true,
            http_status_code: Some(429),
            request: StreamRetryRequest::Sampling,
        }
    );
    // The rollout keeps it, so the wait can be found afterwards.
    assert_eq!(observed.persisted, vec![event.clone()]);
    Ok(())
}

/// A 5xx without advice is reported with Codex's own backoff and the status.
#[tokio::test(flavor = "current_thread")]
async fn server_error_reports_local_backoff() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let observed = fail_once_then_succeed(ResponseTemplate::new(502), /*report*/ true).await?;
    assert_eq!(observed.requests, 2);
    let [(event, requests_seen)] = observed.retries.as_slice() else {
        panic!("expected one scheduled retry, got {:?}", observed.retries);
    };
    assert_eq!(*requests_seen, 1, "reported before the retry was sent");
    assert!(
        Duration::from_millis(event.delay_ms) <= Duration::from_secs(1),
        "delay {} ms",
        event.delay_ms
    );
    assert_eq!(
        event,
        &StreamRetryScheduledEvent {
            attempt: 1,
            max_attempts: Some(2),
            delay_ms: event.delay_ms,
            server_advised: false,
            http_status_code: Some(502),
            request: StreamRetryRequest::Sampling,
        }
    );
    Ok(())
}

/// Off, nothing is reported and the client sees the same events as with it on, less the reports.
#[tokio::test(flavor = "current_thread")]
async fn nothing_is_reported_unless_the_config_asks() -> Result<()> {
    skip_if_no_network!(Ok(()));

    let off = fail_once_then_succeed(rate_limited(), /*report*/ false).await?;
    let on = fail_once_then_succeed(rate_limited(), /*report*/ true).await?;
    assert!(off.retries.is_empty());
    assert!(off.persisted.is_empty());
    assert_eq!(off.requests, 2);
    assert_eq!(
        off.kinds,
        on.kinds
            .into_iter()
            .filter(|kind| kind != "stream_retry_scheduled")
            .collect::<Vec<_>>()
    );
    Ok(())
}
