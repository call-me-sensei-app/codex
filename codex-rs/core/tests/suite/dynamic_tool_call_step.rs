//! Angelo fork: a dynamic tool call names the model request that wrote it (ANGELO.md, "which model
//! request wrote a tool call"). A code-mode cell keeps the request that wrote it: a call the cell
//! makes after it yielded, while a later request is in progress, still names its own request, with
//! `current` naming the later one, and the cell's ID.

use anyhow::Result;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_features::Feature;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::Settings;
use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem;
use codex_protocol::dynamic_tools::DynamicToolCallStep;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolResponse;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::items::DynamicToolCallItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ToolMode;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ThreadSettingsOverrides;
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
use core_test_support::test_codex::turn_permission_fields;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use pretty_assertions::assert_eq;

/// A code-mode thread with the dynamic tools `first`, `second` and `third`.
async fn code_mode_test(server: &wiremock::MockServer) -> Result<TestCodex> {
    let mut builder = test_codex()
        .with_model_info_override("gpt-5.5", |model_info| {
            model_info.tool_mode = Some(ToolMode::CodeMode);
        })
        .with_config(|config| {
            config
                .features
                .enable(Feature::CodeMode)
                .expect("code mode should be enabled");
        });
    let base_test = builder.build_with_auto_env(server).await?;
    let new_thread = base_test
        .thread_manager
        .start_thread(StartThreadOptions {
            dynamic_tools: ["first", "second", "third"]
                .into_iter()
                .map(|name| {
                    DynamicToolSpec::Function(DynamicToolFunctionSpec {
                        output_schema: None,
                        name: name.to_string(),
                        description: format!("The {name} tool."),
                        input_schema: serde_json::json!({
                            "type": "object",
                            "properties": {},
                            "additionalProperties": false,
                        }),
                        defer_loading: false,
                    })
                })
                .collect(),
            ..StartThreadOptions::new(base_test.config.clone())
        })
        .await?;
    let mut test = base_test;
    test.codex = new_thread.thread;
    test.session_configured = new_thread.session_configured;
    Ok(test)
}

async fn start_turn(test: &TestCodex) -> Result<String> {
    let cwd = test.config.cwd.clone();
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, cwd.as_path());
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "run the tools".to_string(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(codex_protocol::protocol::TurnEnvironmentRequests::new(
                    cwd,
                    Vec::new(),
                )),
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                collaboration_mode: Some(CollaborationMode {
                    mode: ModeKind::Default,
                    settings: Settings {
                        model: test.session_configured.model.clone(),
                        reasoning_effort: None,
                        developer_instructions: None,
                    },
                }),
                ..Default::default()
            }),
        )
        .await?;
    Ok(wait_for_event_match(&test.codex, |event| match event {
        EventMsg::TurnStarted(event) => Some(event.turn_id.clone()),
        _ => None,
    })
    .await)
}

/// The next dynamic tool call the thread starts.
async fn next_call(test: &TestCodex) -> DynamicToolCallItem {
    wait_for_event_match(&test.codex, |event| match event {
        EventMsg::ItemStarted(event) => match &event.item {
            TurnItem::DynamicToolCall(item) => Some(item.clone()),
            _ => None,
        },
        _ => None,
    })
    .await
}

async fn answer(test: &TestCodex, call: &DynamicToolCallItem) -> Result<()> {
    test.codex
        .submit(Op::DynamicToolResponse {
            id: call.id.clone(),
            response: DynamicToolResponse {
                content_items: vec![DynamicToolCallOutputContentItem::InputText {
                    text: format!("{} done", call.tool),
                }],
                success: true,
            },
        })
        .await?;
    Ok(())
}

fn step(call: &DynamicToolCallItem) -> (u64, u64) {
    let step = call
        .model_step
        .as_ref()
        .expect("a dynamic call names its step");
    (step.written_in, step.current)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_yielded_cell_call_names_the_request_that_wrote_the_cell() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test(&server).await?;
    // Request 0 writes cell 1: `first`, then `second` once `first` answers. `first` is not
    // answered before the 200 ms yield, so request 1 runs while cell 1 waits.
    responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_custom_tool_call(
                "call-1",
                "exec",
                "// @exec: {\"yield_time_ms\": 200}\nawait tools.first({});\nawait tools.second({});\ntext(\"cell 1 done\");",
            ),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    // Request 1 writes cell 2, which calls `third` (a long yield: request 2 waits for it).
    responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-2"),
            ev_custom_tool_call(
                "call-2",
                "exec",
                "// @exec: {\"yield_time_ms\": 20000}\nawait tools.third({});\ntext(\"cell 2 done\");",
            ),
            ev_completed("resp-2"),
        ]),
    )
    .await;
    responses::mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-3"),
        ]),
    )
    .await;

    let turn_id = start_turn(&test).await?;
    let first = next_call(&test).await;
    let third = next_call(&test).await;
    answer(&test, &first).await?;
    let second = next_call(&test).await;
    answer(&test, &second).await?;
    answer(&test, &third).await?;
    wait_for_event(&test.codex, |event| match event {
        EventMsg::TurnComplete(event) => event.turn_id == turn_id,
        _ => false,
    })
    .await;

    assert_eq!(
        [&first, &second, &third].map(|call| call.tool.as_str()),
        ["first", "second", "third"]
    );
    // `first` while request 0 was the latest; `second` from the same cell after it yielded and
    // request 1 began; `third` from request 1's own cell.
    assert_eq!(
        [step(&first), step(&second), step(&third)],
        [(0, 0), (0, 1), (1, 1)]
    );
    let cell = |call: &DynamicToolCallItem| {
        call.model_step
            .as_ref()
            .and_then(|step: &DynamicToolCallStep| step.exec_cell_id.clone())
    };
    assert!(cell(&first).is_some(), "a cell's call names its cell");
    assert_eq!(cell(&second), cell(&first));
    assert_ne!(cell(&third), cell(&first));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_completed_call_item_carries_no_step() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test(&server).await?;
    responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_custom_tool_call("call-1", "exec", "await tools.first({});"),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    responses::mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-2"),
        ]),
    )
    .await;

    let turn_id = start_turn(&test).await?;
    let first = next_call(&test).await;
    assert_eq!(step(&first), (0, 0));
    answer(&test, &first).await?;
    // The completed item, the one paginated rollouts keep, has no step.
    let completed = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::ItemCompleted(event) => match &event.item {
            TurnItem::DynamicToolCall(item) => Some(item.clone()),
            _ => None,
        },
        _ => None,
    })
    .await;
    assert_eq!(completed.model_step, None);
    wait_for_event(&test.codex, |event| match event {
        EventMsg::TurnComplete(event) => event.turn_id == turn_id,
        _ => false,
    })
    .await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_model_request_is_announced_once_in_order_before_its_calls() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test(&server).await?;
    responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_custom_tool_call("call-1", "exec", "await tools.first({});"),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    responses::mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-2"),
        ]),
    )
    .await;

    let turn_id = start_turn(&test).await?;
    // Every event of the turn, in order: request starts and the dynamic call, answered at once.
    let mut seen = Vec::new();
    loop {
        let event = wait_for_event_match(&test.codex, |event| match event {
            EventMsg::ModelRequestStarted(started) => Some(format!("request {}", started.request)),
            EventMsg::ItemStarted(event) => match &event.item {
                TurnItem::DynamicToolCall(item) => Some(format!("call {}", item.id)),
                _ => None,
            },
            EventMsg::TurnComplete(event) if event.turn_id == turn_id => Some("end".to_string()),
            _ => None,
        })
        .await;
        if let Some(id) = event.strip_prefix("call ") {
            test.codex
                .submit(Op::DynamicToolResponse {
                    id: id.to_string(),
                    response: DynamicToolResponse {
                        content_items: Vec::new(),
                        success: true,
                    },
                })
                .await?;
            seen.push("call".to_string());
            continue;
        }
        let end = event == "end";
        seen.push(event);
        if end {
            break;
        }
    }
    assert_eq!(seen, ["request 0", "call", "request 1", "end"]);
    Ok(())
}
