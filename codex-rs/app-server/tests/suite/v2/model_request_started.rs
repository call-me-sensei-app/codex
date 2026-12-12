//! Angelo fork: `turn/modelRequestStarted` reaches a v2 client once per model request of a turn,
//! numbered from 0 as `item/tool/call`'s `modelStep` numbers them.

use anyhow::Context;
use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::create_final_assistant_message_sse_response;
use app_test_support::create_mock_responses_server_sequence_unchecked;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ModelRequestStartedNotification;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::UserInput as V2UserInput;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;
use tokio::time::timeout;

#[cfg(windows)]
const DEFAULT_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25);
#[cfg(not(windows))]
const DEFAULT_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

#[tokio::test]
async fn each_model_request_of_a_turn_is_announced_in_order() -> Result<()> {
    // Request 0 calls a tool the thread does not have (its output is an error), request 1 answers.
    let responses = vec![
        responses::sse(vec![
            responses::ev_response_created("resp-1"),
            responses::ev_function_call("call-1", "no_such_tool", &json!({}).to_string()),
            responses::ev_completed("resp-1"),
        ]),
        create_final_assistant_message_sse_response("Done")?,
    ];
    let server = create_mock_responses_server_sequence_unchecked(responses).await;
    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;
    let ThreadStartResponse { thread, .. } = mcp
        .start_thread(ThreadStartParams {
            model: Some("mock-model".to_string()),
            ..Default::default()
        })
        .await?;
    let TurnStartResponse { turn } = mcp
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: thread.id.clone(),
                input: vec![V2UserInput::Text {
                    text: "Go".to_string(),
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            },
        })
        .await?;

    let mut started = Vec::new();
    timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let notification = mcp
                .read_stream_until_matching_notification(
                    "model request start or turn completion",
                    |notification| {
                        matches!(
                            notification.method.as_str(),
                            "turn/modelRequestStarted" | "turn/completed"
                        )
                    },
                )
                .await?;
            if notification.method == "turn/completed" {
                return Ok::<(), anyhow::Error>(());
            }
            let params = notification
                .params
                .context("turn/modelRequestStarted params")?;
            started.push(serde_json::from_value::<ModelRequestStartedNotification>(
                params,
            )?);
        }
    })
    .await??;

    assert_eq!(
        started,
        (0..2)
            .map(|request| ModelRequestStartedNotification {
                thread_id: thread.id.clone(),
                turn_id: turn.id.clone(),
                request,
            })
            .collect::<Vec<_>>()
    );
    Ok(())
}
