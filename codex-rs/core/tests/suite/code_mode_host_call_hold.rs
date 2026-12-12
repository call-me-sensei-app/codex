//! An exec cell whose yield timer fires while a call to a dynamic tool the client lists in
//! the config's `code_mode_hold_dynamic_tools` is unanswered is held open until the answer, so the
//! model gets the result in one exec output instead of a yield and `wait` requests. A cell that
//! yields with no such call outstanding (none at all, or an unlisted dynamic tool's), or that asks
//! to yield with `yield_control()`, still yields. The hold works with instant interrupt off too.

use anyhow::Result;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_features::Feature;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::Settings;
use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceTool;
use codex_protocol::dynamic_tools::DynamicToolResponse;
use codex_protocol::dynamic_tools::DynamicToolSpec;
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
use std::time::Duration;

/// How long the host takes to answer: many times the cell's 200 ms yield time.
const ANSWER_DELAY: Duration = Duration::from_millis(1500);

/// A code-mode thread with the dynamic tools `workers_status` and `more__job_status` (a namespaced
/// tool, listed by its own name `job_status`), both listed as waits unless `held` is false, and
/// `move_object` (never listed).
async fn code_mode_test_with_status_tool(server: &wiremock::MockServer) -> Result<TestCodex> {
    code_mode_test_with_tools(server, /*held*/ true).await
}

async fn code_mode_test_with_tools(server: &wiremock::MockServer, held: bool) -> Result<TestCodex> {
    code_mode_test_with(server, held, /*instant_interrupt*/ true).await
}

/// As `code_mode_test_with_tools`, with instant interrupt on or off (Angelo launches with it off,
/// so no step has a preempt token).
async fn code_mode_test_with(
    server: &wiremock::MockServer,
    held: bool,
    instant_interrupt: bool,
) -> Result<TestCodex> {
    let mut builder = test_codex()
        .with_model_info_override("gpt-5.5", |model_info| {
            model_info.tool_mode = Some(ToolMode::CodeMode);
        })
        .with_config(move |config| {
            config
                .features
                .enable(Feature::CodeMode)
                .expect("code mode should be enabled");
            if !instant_interrupt {
                config
                    .features
                    .disable(Feature::InstantInterrupt)
                    .expect("instant interrupt should be disabled");
            }
            if held {
                config.code_mode.hold_dynamic_tools =
                    vec!["workers_status".to_string(), "job_status".to_string()];
            }
        });
    let base_test = builder.build_with_auto_env(server).await?;
    let new_thread = base_test
        .thread_manager
        .start_thread(StartThreadOptions {
            dynamic_tools: [
                (
                    "workers_status",
                    "Waits until a worker finishes, then reports.",
                ),
                ("move_object", "Moves an object."),
            ]
            .into_iter()
            .map(|(name, description)| {
                DynamicToolSpec::Function(DynamicToolFunctionSpec {
                    output_schema: None,
                    name: name.to_string(),
                    description: description.to_string(),
                    input_schema: serde_json::json!({
                        "type": "object",
                        "properties": {},
                        "additionalProperties": false,
                    }),
                    defer_loading: false,
                })
            })
            .chain([DynamicToolSpec::Namespace(DynamicToolNamespaceSpec {
                name: "more".to_string(),
                description: "More tools.".to_string(),
                tools: vec![DynamicToolNamespaceTool::Function(
                    DynamicToolFunctionSpec {
                        output_schema: None,
                        name: "job_status".to_string(),
                        description: "Waits until a job finishes, then reports.".to_string(),
                        input_schema: serde_json::json!({
                            "type": "object",
                            "properties": {},
                            "additionalProperties": false,
                        }),
                        defer_loading: false,
                    },
                )],
            })])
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
                text: "wait for the workers".to_string(),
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

/// The text the model received as `call_id`'s output.
fn exec_output(request: &responses::ResponsesRequest, call_id: &str) -> String {
    request.custom_tool_call_output(call_id)["output"].to_string()
}

/// Runs one exec whose `tool` call the client answers after `ANSWER_DELAY`; the exec's output.
async fn exec_with_slow_answer(held: bool, tool: &str) -> Result<String> {
    exec_with_slow_answer_in(held, tool, /*instant_interrupt*/ true).await
}

async fn exec_with_slow_answer_in(
    held: bool,
    tool: &str,
    instant_interrupt: bool,
) -> Result<String> {
    let server = responses::start_mock_server().await;
    let test = code_mode_test_with(&server, held, instant_interrupt).await?;
    responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_custom_tool_call(
                "call-1",
                "exec",
                &format!(
                    "// @exec: {{\"yield_time_ms\": 200}}\ntext(\"before\");\nconst status = await tools.{tool}({{}});\ntext(JSON.stringify(status));"
                ),
            ),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    let after_exec = responses::mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-2"),
        ]),
    )
    .await;
    let turn_id = start_turn(&test).await?;
    let request = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::DynamicToolCallRequest(request) => Some(request.clone()),
        _ => None,
    })
    .await;
    tokio::time::sleep(ANSWER_DELAY).await;
    test.codex
        .submit(Op::DynamicToolResponse {
            id: request.call_id,
            response: DynamicToolResponse {
                content_items: vec![DynamicToolCallOutputContentItem::InputText {
                    text: "worker 1 done".to_string(),
                }],
                success: true,
            },
        })
        .await?;
    wait_for_event(&test.codex, |event| match event {
        EventMsg::TurnComplete(event) => event.turn_id == turn_id,
        _ => false,
    })
    .await;
    Ok(exec_output(&after_exec.single_request(), "call-1"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_namespaced_tool_listed_by_its_own_name_is_held() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let output = exec_with_slow_answer(/*held*/ true, "more__job_status").await?;
    assert_eq!(
        (
            output.contains("Script completed"),
            output.contains("worker 1 done")
        ),
        (true, true),
        "{output}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listed_tool_is_held_with_instant_interrupt_off() -> Result<()> {
    skip_if_no_network!(Ok(()));
    // Angelo's launch: with no preempt token the cell is still held until the answer, so the
    // model never reads "Script running" and ends its turn with the call unanswered.
    let output = exec_with_slow_answer_in(/*held*/ true, "workers_status", false).await?;
    assert_eq!(
        (
            output.contains("Script completed"),
            output.contains("worker 1 done")
        ),
        (true, true),
        "{output}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unlisted_slow_dynamic_tool_still_yields() -> Result<()> {
    skip_if_no_network!(Ok(()));
    // The same slow answer: a dynamic tool the client did not list, or no list at all.
    for (held, tool) in [(true, "move_object"), (false, "workers_status")] {
        let output = exec_with_slow_answer(held, tool).await?;
        assert_eq!(
            (
                output.contains("Script running"),
                output.contains("worker 1 done")
            ),
            (true, false),
            "{tool}: {output}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_is_held_open_until_a_slow_dynamic_tool_answers() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test_with_status_tool(&server).await?;
    responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_custom_tool_call(
                "call-1",
                "exec",
                "// @exec: {\"yield_time_ms\": 200}\ntext(\"before\");\nconst status = await tools.workers_status({});\ntext(JSON.stringify(status));",
            ),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    let after_exec = responses::mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-2"),
        ]),
    )
    .await;

    let turn_id = start_turn(&test).await?;
    let request = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::DynamicToolCallRequest(request) => Some(request.clone()),
        _ => None,
    })
    .await;
    tokio::time::sleep(ANSWER_DELAY).await;
    test.codex
        .submit(Op::DynamicToolResponse {
            id: request.call_id,
            response: DynamicToolResponse {
                content_items: vec![DynamicToolCallOutputContentItem::InputText {
                    text: "worker 1 done".to_string(),
                }],
                success: true,
            },
        })
        .await?;
    wait_for_event(&test.codex, |event| match event {
        EventMsg::TurnComplete(event) => event.turn_id == turn_id,
        _ => false,
    })
    .await;

    // One model request after the exec: its output is the finished cell, not a yield.
    let output = exec_output(&after_exec.single_request(), "call-1");
    assert_eq!(
        (
            output.contains("Script completed"),
            output.contains("Script running"),
            output.contains("before"),
            output.contains("worker 1 done"),
        ),
        (true, false, true, true),
        "{output}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_without_a_pending_host_call_still_yields() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test_with_status_tool(&server).await?;
    responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_custom_tool_call(
                "call-1",
                "exec",
                "// @exec: {\"yield_time_ms\": 200}\ntext(\"working\");\nawait new Promise((resolve) => setTimeout(resolve, 3000));",
            ),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    let after_exec = responses::mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-2"),
        ]),
    )
    .await;

    let turn_id = start_turn(&test).await?;
    wait_for_event(&test.codex, |event| match event {
        EventMsg::TurnComplete(event) => event.turn_id == turn_id,
        _ => false,
    })
    .await;

    let output = exec_output(&after_exec.single_request(), "call-1");
    assert_eq!(
        (
            output.contains("Script running"),
            output.contains("working")
        ),
        (true, true),
        "{output}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_that_asks_to_yield_is_not_held_for_a_pending_host_call() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test_with_status_tool(&server).await?;
    responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_custom_tool_call(
                "call-1",
                "exec",
                "// @exec: {\"yield_time_ms\": 10000}\nconst status = tools.workers_status({});\nawait new Promise((resolve) => setTimeout(resolve, 300));\ntext(\"started\");\nyield_control();\ntext(JSON.stringify(await status));",
            ),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    let after_exec = responses::mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("msg-1", "started it"),
            ev_completed("resp-2"),
        ]),
    )
    .await;

    let turn_id = start_turn(&test).await?;
    let request = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::DynamicToolCallRequest(request) => Some(request.clone()),
        _ => None,
    })
    .await;
    // The model gets the yield while the host call is still unanswered. (The cell sleeps 300 ms
    // before yielding so that core has the call pending: a hold would then keep the exec open.)
    let output = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if let Some(request) = after_exec.requests().into_iter().next() {
                break exec_output(&request, "call-1");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    assert_eq!(
        (
            output.contains("Script running"),
            output.contains("started")
        ),
        (true, true),
        "{output}"
    );
    test.codex
        .submit(Op::DynamicToolResponse {
            id: request.call_id,
            response: DynamicToolResponse {
                content_items: vec![DynamicToolCallOutputContentItem::InputText {
                    text: "worker 1 done".to_string(),
                }],
                success: true,
            },
        })
        .await?;
    wait_for_event(&test.codex, |event| match event {
        EventMsg::TurnComplete(event) => event.turn_id == turn_id,
        _ => false,
    })
    .await;
    Ok(())
}

/// Starts an exec that awaits `workers_status` (listed) with a 200 ms yield and returns once the
/// call is pending and the exec has been held for a second: no model request went out meanwhile.
async fn start_held_exec(
    server: &wiremock::MockServer,
    test: &TestCodex,
) -> Result<(String, responses::ResponseMock)> {
    responses::mount_sse_once(
        server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_custom_tool_call(
                "call-1",
                "exec",
                "// @exec: {\"yield_time_ms\": 200}\nconst status = await tools.workers_status({});\ntext(JSON.stringify(status));",
            ),
            ev_completed("resp-1"),
        ]),
    )
    .await;
    let after_exec = responses::mount_sse_once(
        server,
        sse(vec![
            ev_assistant_message("msg-1", "noted"),
            ev_completed("resp-2"),
        ]),
    )
    .await;
    let turn_id = start_turn(test).await?;
    wait_for_event_match(&test.codex, |event| match event {
        EventMsg::DynamicToolCallRequest(request) => Some(request.clone()),
        _ => None,
    })
    .await;
    // Well past the 200 ms yield: a yield that reached the model would have sent a request.
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(
        after_exec.requests().len(),
        0,
        "the exec is held, not yielded"
    );
    Ok((turn_id, after_exec))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupt_ends_a_held_exec_at_once() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test_with_status_tool(&server).await?;
    start_held_exec(&server, &test).await?;
    test.codex.submit(Op::Interrupt).await?;
    tokio::time::timeout(
        Duration::from_secs(5),
        wait_for_event(&test.codex, |event| {
            matches!(event, EventMsg::TurnAborted(_))
        }),
    )
    .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_steer_releases_a_held_exec_at_once() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test_with_status_tool(&server).await?;
    let (turn_id, after_exec) = start_held_exec(&server, &test).await?;
    // New input mid-hold preempts the step: the model gets the yield (the call still unanswered).
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: "also check the lights".to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    let output = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(request) = after_exec.requests().into_iter().next() {
                break exec_output(&request, "call-1");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    assert!(output.contains("Script running"), "{output}");
    tokio::time::timeout(
        Duration::from_secs(10),
        wait_for_event(&test.codex, |event| match event {
            EventMsg::TurnComplete(event) => event.turn_id == turn_id,
            _ => false,
        }),
    )
    .await?;
    Ok(())
}
