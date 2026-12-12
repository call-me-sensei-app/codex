//! Angelo fork: dynamic tools the client lists in `serial_dynamic_tools` run one call at a time,
//! as every dynamic tool did before upstream let them run in parallel (#54654). A code-mode cell's
//! `Promise.all` over a listed tool sends the second call only once the first is answered; an
//! unlisted tool keeps upstream's behavior (`code_mode_dynamic_tools_tests.rs`).

use anyhow::Result;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_features::Feature;
use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem;
use codex_protocol::dynamic_tools::DynamicToolCallRequest;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolResponse;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::openai_models::ToolMode;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::user_input::UserInput;
use core_test_support::responses;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_custom_tool_call;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::sse;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use pretty_assertions::assert_eq;
use std::time::Duration;

/// How long the test waits for a second call that must not come while the first is unanswered.
const QUIET: Duration = Duration::from_millis(1500);

async fn start(server: &wiremock::MockServer, serial: Vec<String>) -> Result<TestCodex> {
    let mut builder = test_codex()
        .with_model_info_override("gpt-5.5", |model_info| {
            model_info.tool_mode = Some(ToolMode::CodeMode);
        })
        .with_config(move |config| {
            config
                .features
                .enable(Feature::CodeMode)
                .expect("code mode should be enabled");
            config.code_mode.serial_dynamic_tools = serial;
        });
    let mut test = builder.build_with_auto_env(server).await?;
    let new_thread = test
        .thread_manager
        .start_thread(StartThreadOptions {
            dynamic_tools: vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
                output_schema: None,
                name: "lookup".to_string(),
                description: "Look up a value by key.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "required": ["key"],
                    "additionalProperties": false,
                }),
                defer_loading: false,
            })],
            ..StartThreadOptions::new(test.config.clone())
        })
        .await?;
    test.codex = new_thread.thread;
    test.session_configured = new_thread.session_configured;
    responses::mount_sse_once(
        server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_custom_tool_call(
                "call-1",
                "exec",
                "const results = await Promise.all([tools.lookup({ key: \"A\" }), tools.lookup({ key: \"B\" })]);\ntext(JSON.stringify(results));",
            ),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    responses::mount_sse_once(
        server,
        sse(vec![
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-2"),
        ]),
    )
    .await;
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "Look up A and B.".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    Ok(test)
}

async fn next_request(test: &TestCodex) -> DynamicToolCallRequest {
    wait_for_event_match(&test.codex, |event| match event {
        EventMsg::DynamicToolCallRequest(request) => Some(request.clone()),
        _ => None,
    })
    .await
}

async fn answer(test: &TestCodex, request: DynamicToolCallRequest) -> Result<()> {
    let key = request.arguments["key"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    test.codex
        .submit(Op::DynamicToolResponse {
            id: request.call_id,
            response: DynamicToolResponse {
                content_items: vec![DynamicToolCallOutputContentItem::InputText {
                    text: format!("value-{key}"),
                }],
                success: true,
            },
        })
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listed_dynamic_tool_runs_one_call_at_a_time() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = start(&server, vec!["lookup".to_string()]).await?;
    let first = next_request(&test).await;
    let early = tokio::time::timeout(QUIET, next_request(&test)).await;
    assert!(
        early.is_err(),
        "a second listed call reached the client while the first was unanswered"
    );
    answer(&test, first).await?;
    let second = next_request(&test).await;
    answer(&test, second).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unlisted_dynamic_tool_still_runs_in_parallel() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = start(&server, vec!["another_tool".to_string()]).await?;
    let first = next_request(&test).await;
    let second = next_request(&test).await;
    assert_eq!(first.call_id == second.call_id, false);
    answer(&test, second).await?;
    answer(&test, first).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    Ok(())
}
