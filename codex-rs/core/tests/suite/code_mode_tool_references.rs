//! With `code_mode_report_tool_references` on, a code-mode exec cell's streamed source reports
//! each tool it names as a call (`CodeModeToolReferenced`) while the model is still writing the
//! cell, before the cell runs and its call reaches the client. Off (the default), nothing is sent.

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
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::turn_permission_fields;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use pretty_assertions::assert_eq;
use serde_json::json;

fn function(name: &str) -> DynamicToolFunctionSpec {
    DynamicToolFunctionSpec {
        name: name.to_string(),
        description: format!("The {name} tool."),
        input_schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
        defer_loading: false,
    }
}

/// A code-mode thread with the dynamic tool `move_object` and `job_status` in the namespace `more`.
async fn code_mode_thread(server: &wiremock::MockServer, report: bool) -> Result<TestCodex> {
    let mut builder = test_codex()
        .with_model_info_override("gpt-5.5", |model_info| {
            model_info.tool_mode = Some(ToolMode::CodeMode);
        })
        .with_config(move |config| {
            config
                .features
                .enable(Feature::CodeMode)
                .expect("code mode should be enabled");
            config.code_mode.report_tool_references = report;
        });
    let base_test = builder.build_with_auto_env(server).await?;
    let new_thread = base_test
        .thread_manager
        .start_thread(StartThreadOptions {
            dynamic_tools: vec![
                DynamicToolSpec::Function(function("move_object")),
                DynamicToolSpec::Namespace(DynamicToolNamespaceSpec {
                    name: "more".to_string(),
                    description: "More tools.".to_string(),
                    tools: vec![DynamicToolNamespaceTool::Function(function("job_status"))],
                }),
            ],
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
                text: "move it".to_string(),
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

/// What the client saw of one exec whose source streams in `chunks` (each tool name cut in two),
/// in order: `referenced:<call>:<tools>` for each report, `call:<tool>` for each dynamic tool call.
async fn stream_exec(report: bool) -> Result<Vec<String>> {
    let server = responses::start_mock_server().await;
    let test = code_mode_thread(&server, report).await?;
    let chunks = [
        "// tools.move_obj",
        "ect() is how to move it\nconst r = await tools.mo",
        "ve_object({});\nif (false) { await tools.more__job",
        "_status({}); }\nawait tools.move_object({});\ntext(\"ok\");",
    ];
    let mut events = vec![
        ev_response_created("resp-1"),
        json!({
            "type": "response.output_item.added",
            "item": {"type": "custom_tool_call", "call_id": "call-1", "name": "exec", "input": ""},
        }),
    ];
    events.extend(chunks.iter().map(|delta| {
        json!({"type": "response.custom_tool_call_input.delta", "call_id": "call-1", "delta": delta})
    }));
    events.push(ev_custom_tool_call("call-1", "exec", &chunks.concat()));
    events.push(ev_completed("resp-1"));
    responses::mount_sse_once(&server, sse(events)).await;
    responses::mount_sse_once(
        &server,
        sse(vec![
            ev_assistant_message("msg-1", "done"),
            ev_completed("resp-2"),
        ]),
    )
    .await;
    let turn_id = start_turn(&test).await?;
    let mut seen = Vec::new();
    loop {
        let event = wait_for_event(&test.codex, |event| {
            matches!(
                event,
                EventMsg::CodeModeToolReferenced(_)
                    | EventMsg::DynamicToolCallRequest(_)
                    | EventMsg::TurnComplete(_)
            )
        })
        .await;
        match event {
            EventMsg::CodeModeToolReferenced(event) => {
                seen.push(format!(
                    "referenced:{}:{}",
                    event.call_id,
                    event.tools.join(",")
                ));
            }
            EventMsg::DynamicToolCallRequest(request) => {
                seen.push(format!("call:{}", request.tool));
                test.codex
                    .submit(Op::DynamicToolResponse {
                        id: request.call_id,
                        response: DynamicToolResponse {
                            content_items: vec![DynamicToolCallOutputContentItem::InputText {
                                text: "moved".to_string(),
                            }],
                            success: true,
                        },
                    })
                    .await?;
            }
            EventMsg::TurnComplete(event) if event.turn_id == turn_id => break,
            _ => {}
        }
    }
    Ok(seen)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tools_named_as_calls_are_reported_while_the_cell_streams_before_it_runs() -> Result<()> {
    assert_eq!(
        stream_exec(/*report*/ true).await?,
        vec![
            // The comment's call is reported (the scan is lexical), once; the namespaced name as
            // written; neither again for the later mentions.
            "referenced:call-1:move_object".to_string(),
            "referenced:call-1:more__job_status".to_string(),
            "call:move_object".to_string(),
            "call:move_object".to_string(),
        ]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_reported_unless_the_config_asks() -> Result<()> {
    assert_eq!(
        stream_exec(/*report*/ false).await?,
        vec![
            "call:move_object".to_string(),
            "call:move_object".to_string()
        ]
    );
    Ok(())
}
