//! `ModelInputImages` proves which inline images reached the model: on the first event of each
//! sampling request that shows the provider consumed its input (model output or
//! `response.completed`, never `response.created` alone), the images newly in that request's
//! input are reported once, by the SHA-256 of the bytes sent (and of the bytes the tool
//! returned, when Codex re-encoded them). These tests run the real code-mode host with a dynamic
//! tool that returns a picture, as Angelo's tools do.

use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_features::Feature;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::Settings;
use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolResponse;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ToolMode;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ModelInputImage;
use codex_protocol::protocol::ModelInputImagesEvent;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::user_input::UserInput;
use core_test_support::responses;
use core_test_support::responses::ResponseMock;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_custom_tool_call;
use core_test_support::responses::ev_message_item_added;
use core_test_support::responses::ev_output_text_delta;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::sse;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::TestCodexBuilder;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::turn_permission_fields;
use core_test_support::wait_for_event_with_timeout;
use image::DynamicImage;
use image::ImageBuffer;
use image::Rgba;
use pretty_assertions::assert_eq;
use sha2::Digest;
use sha2::Sha256;
use std::io::Cursor;
use std::time::Duration;

/// A script that forwards the picture the dynamic tool returns.
const FORWARD_PICTURE: &str = "const r = await tools.render_view({});\nimage(r);";

async fn code_mode_test_with_render_tool(server: &wiremock::MockServer) -> Result<TestCodex> {
    code_mode_test_with_render_tool_forwarding(server, /*forward*/ false).await
}

/// `forward`: list `render_view` in `code_mode_forward_dynamic_tool_images`, so its pictures
/// reach the model whether or not the script forwards them.
async fn code_mode_test_with_render_tool_forwarding(
    server: &wiremock::MockServer,
    forward: bool,
) -> Result<TestCodex> {
    let base_test = code_mode_builder(forward)
        .build_with_auto_env(server)
        .await?;
    with_render_tool(base_test).await
}

fn code_mode_builder(forward: bool) -> TestCodexBuilder {
    test_codex()
        .with_model_info_override("gpt-5.5", |model_info| {
            model_info.tool_mode = Some(ToolMode::CodeMode);
        })
        .with_config(move |config| {
            config
                .features
                .enable(Feature::CodeMode)
                .expect("code mode should be enabled");
            if forward {
                config.code_mode.forward_dynamic_tool_images = vec!["render_view".to_string()];
            }
        })
}

/// A thread of `base_test` with the `render_view` dynamic tool.
async fn with_render_tool(base_test: TestCodex) -> Result<TestCodex> {
    let new_thread = base_test
        .thread_manager
        .start_thread(StartThreadOptions {
            dynamic_tools: vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
                output_schema: None,
                name: "render_view".to_string(),
                description: "Renders the viewport and returns the picture.".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false,
                }),
                defer_loading: false,
            })],
            ..StartThreadOptions::new(base_test.config.clone())
        })
        .await?;
    let mut test = base_test;
    test.codex = new_thread.thread;
    test.session_configured = new_thread.session_configured;
    Ok(test)
}

fn png(width: u32, height: u32) -> Result<Vec<u8>> {
    let image = ImageBuffer::from_pixel(width, height, Rgba([20, 40, 60, 255]));
    let mut encoded = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(image).write_to(&mut encoded, image::ImageFormat::Png)?;
    Ok(encoded.into_inner())
}

fn data_url(bytes: &[u8]) -> String {
    format!("data:image/png;base64,{}", BASE64_STANDARD.encode(bytes))
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The bytes of every input image in `call_id`'s exec output, as the request carried them.
fn exec_output_image_bytes(request: &responses::ResponsesRequest, call_id: &str) -> Vec<Vec<u8>> {
    exec_output_images(request, call_id)
        .into_iter()
        .map(|(_, bytes)| bytes)
        .collect()
}

/// Each input image in `call_id`'s exec output: its position in the output and its bytes.
fn exec_output_images(request: &responses::ResponsesRequest, call_id: &str) -> Vec<(u32, Vec<u8>)> {
    output_images(&request.custom_tool_call_output(call_id))
}

/// Each input image of one tool output item: its position in the output and its bytes.
fn output_images(output: &serde_json::Value) -> Vec<(u32, Vec<u8>)> {
    output["output"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, item)| item["type"] == "input_image")
        .filter_map(|(index, item)| Some((index, item["image_url"].as_str()?)))
        .filter_map(|(index, url)| Some((index, url.split_once(',')?.1)))
        .filter_map(|(index, payload)| {
            Some((
                u32::try_from(index).ok()?,
                BASE64_STANDARD.decode(payload).ok()?,
            ))
        })
        .collect()
}

/// Mounts the model's exec call `call-1` running `script`.
async fn mount_exec_call(server: &wiremock::MockServer, script: &str) {
    responses::mount_sse_once(
        server,
        sse(vec![
            ev_response_created("resp-1"),
            ev_custom_tool_call("call-1", "exec", script),
            ev_completed("resp-1"),
        ]),
    )
    .await;
}

async fn mount_final_answer(server: &wiremock::MockServer, response_id: &str) -> ResponseMock {
    responses::mount_sse_once(
        server,
        sse(vec![
            ev_response_created(response_id),
            ev_assistant_message("msg-final", "done"),
            ev_completed(response_id),
        ]),
    )
    .await
}

/// Runs one turn, answering the dynamic tool with `picture`, and returns every
/// `ModelInputImages` event the turn produced.
async fn run_turn(test: &TestCodex, picture: &[u8]) -> Result<Vec<ModelInputImagesEvent>> {
    let cwd = test.config.cwd.clone();
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, cwd.as_path());
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "look at the viewport".to_string(),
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

    let mut reports = Vec::new();
    loop {
        match wait_for_event_with_timeout(&test.codex, |_| true, Duration::from_secs(60)).await {
            EventMsg::DynamicToolCallRequest(request) => {
                test.codex
                    .submit(Op::DynamicToolResponse {
                        id: request.call_id,
                        response: DynamicToolResponse {
                            content_items: vec![DynamicToolCallOutputContentItem::InputImage {
                                image_url: data_url(picture).into(),
                            }],
                            success: true,
                        },
                    })
                    .await?;
            }
            EventMsg::ModelInputImages(event) => reports.push(event),
            EventMsg::TurnComplete(_) => return Ok(reports),
            _ => {}
        }
    }
}

fn exec_image(sha256: String, source_sha256: Option<String>) -> ModelInputImage {
    ModelInputImage {
        // History assigns the exec output its own item ID; it is checked separately.
        item_id: None,
        call_id: Some("call-1".to_string()),
        content_index: 1,
        sha256,
        source_sha256,
    }
}

/// The reports with item IDs checked present and cleared, for comparison.
fn without_item_ids(mut reports: Vec<ModelInputImagesEvent>) -> Vec<ModelInputImagesEvent> {
    for report in &mut reports {
        for image in &mut report.images {
            assert!(
                image
                    .item_id
                    .as_deref()
                    .is_some_and(|id| id.starts_with("ctco_")),
                "{image:?}"
            );
            image.item_id = None;
        }
    }
    reports
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forwarded_tool_picture_is_reported_once_when_the_model_answers() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test_with_render_tool(&server).await?;
    mount_exec_call(&server, FORWARD_PICTURE).await;
    let final_request = mount_final_answer(&server, "resp-2").await;
    let picture = png(16, 16)?;

    let reports = run_turn(&test, &picture).await?;

    // The request after the exec carried the picture unchanged.
    assert_eq!(
        exec_output_image_bytes(&final_request.single_request(), "call-1"),
        vec![picture.clone()]
    );
    assert_eq!(
        without_item_ids(reports),
        vec![ModelInputImagesEvent {
            response_id: Some("resp-2".to_string()),
            images: vec![exec_image(sha256_hex(&picture), None)],
        }]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picture_the_script_does_not_forward_is_not_reported() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test_with_render_tool(&server).await?;
    mount_exec_call(&server, "const r = await tools.render_view({});\ntext(r);").await;
    let final_request = mount_final_answer(&server, "resp-2").await;

    let reports = run_turn(&test, &png(16, 16)?).await?;

    assert_eq!(
        exec_output_image_bytes(&final_request.single_request(), "call-1"),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(reports, Vec::new());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resized_picture_names_the_bytes_the_tool_returned() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test_with_render_tool(&server).await?;
    mount_exec_call(&server, FORWARD_PICTURE).await;
    let final_request = mount_final_answer(&server, "resp-2").await;
    // Wider than every prompt-image limit, so Codex resizes it.
    let picture = png(6401, 100)?;

    let reports = run_turn(&test, &picture).await?;

    let sent = exec_output_image_bytes(&final_request.single_request(), "call-1");
    assert_eq!(sent.len(), 1);
    assert_ne!(sent[0], picture, "the picture should have been resized");
    assert_eq!(
        without_item_ids(reports),
        vec![ModelInputImagesEvent {
            response_id: Some("resp-2".to_string()),
            images: vec![exec_image(sha256_hex(&sent[0]), Some(sha256_hex(&picture)))],
        }]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_request_reports_nothing_and_its_successful_retry_reports_once() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test_with_render_tool(&server).await?;
    mount_exec_call(&server, FORWARD_PICTURE).await;
    // The provider closes the stream without `response.created` or `response.completed`.
    let failed_request = responses::mount_sse_once(&server, sse(Vec::new())).await;
    let retried_request = mount_final_answer(&server, "resp-2").await;
    let picture = png(16, 16)?;

    let reports = run_turn(&test, &picture).await?;

    // Both attempts carried the picture; only the accepted one reports it.
    assert_eq!(
        exec_output_image_bytes(&failed_request.single_request(), "call-1"),
        vec![picture.clone()]
    );
    assert_eq!(
        exec_output_image_bytes(&retried_request.single_request(), "call-1"),
        vec![picture.clone()]
    );
    assert_eq!(
        without_item_ids(reports),
        vec![ModelInputImagesEvent {
            response_id: Some("resp-2".to_string()),
            images: vec![exec_image(sha256_hex(&picture), None)],
        }]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picture_in_history_is_reported_by_its_first_request_only() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test_with_render_tool(&server).await?;
    mount_exec_call(&server, FORWARD_PICTURE).await;
    // The model answers the picture with another exec, so a third request carries it again.
    let second_request = responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-2"),
            ev_custom_tool_call("call-2", "exec", "text(\"noted\");"),
            ev_completed("resp-2"),
        ]),
    )
    .await;
    let third_request = mount_final_answer(&server, "resp-3").await;
    let picture = png(16, 16)?;

    let reports = run_turn(&test, &picture).await?;

    for request in [&second_request, &third_request] {
        assert_eq!(
            exec_output_image_bytes(&request.single_request(), "call-1"),
            vec![picture.clone()]
        );
    }
    assert_eq!(
        without_item_ids(reports),
        vec![ModelInputImagesEvent {
            response_id: Some("resp-2".to_string()),
            images: vec![exec_image(sha256_hex(&picture), None)],
        }]
    );
    Ok(())
}

/// With the tool-image delivery patch: a script that never calls `image()` still gets the
/// listed tool's picture into the model's input, appended to the exec output, and the event
/// lists it exactly once, under the exec call that carried it, even though a later request
/// carries it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_auto_forwarded_picture_is_reported_once_under_its_exec_call() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test_with_render_tool_forwarding(&server, /*forward*/ true).await?;
    mount_exec_call(
        &server,
        "const r = await tools.render_view({});\ntext(\"rendered\");",
    )
    .await;
    let second_request = responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-2"),
            ev_custom_tool_call("call-2", "exec", "text(\"noted\");"),
            ev_completed("resp-2"),
        ]),
    )
    .await;
    let third_request = mount_final_answer(&server, "resp-3").await;
    let picture = png(16, 16)?;

    let reports = run_turn(&test, &picture).await?;

    let second = second_request.single_request();
    let delivered = exec_output_images(&second, "call-1");
    assert_eq!(
        delivered
            .iter()
            .map(|(_, bytes)| bytes.clone())
            .collect::<Vec<_>>(),
        vec![picture.clone()],
        "the picture should be appended once"
    );
    assert_eq!(
        exec_output_image_bytes(&third_request.single_request(), "call-1"),
        vec![picture.clone()]
    );
    assert_eq!(
        without_item_ids(reports),
        vec![ModelInputImagesEvent {
            response_id: Some("resp-2".to_string()),
            images: vec![ModelInputImage {
                item_id: None,
                call_id: Some("call-1".to_string()),
                content_index: delivered[0].0,
                sha256: sha256_hex(&picture),
                source_sha256: None,
            }],
        }]
    );
    Ok(())
}

/// With delivery on and a script that also forwards: the picture enters the input once (the
/// turn's dedupe), and the event lists it once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picture_both_forwarded_and_listed_is_reported_once() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test_with_render_tool_forwarding(&server, /*forward*/ true).await?;
    mount_exec_call(&server, FORWARD_PICTURE).await;
    let final_request = mount_final_answer(&server, "resp-2").await;
    let picture = png(16, 16)?;

    let reports = run_turn(&test, &picture).await?;

    let delivered = exec_output_images(&final_request.single_request(), "call-1");
    assert_eq!(
        delivered
            .iter()
            .map(|(_, bytes)| bytes.clone())
            .collect::<Vec<_>>(),
        vec![picture.clone()]
    );
    assert_eq!(
        without_item_ids(reports),
        vec![ModelInputImagesEvent {
            response_id: Some("resp-2".to_string()),
            images: vec![ModelInputImage {
                item_id: None,
                call_id: Some("call-1".to_string()),
                content_index: delivered[0].0,
                sha256: sha256_hex(&picture),
                source_sha256: None,
            }],
        }]
    );
    Ok(())
}

/// `response.created` alone is not proof: a request the provider fails after it (the stream
/// ends before any output) reports nothing, and its successful retry reports once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_failed_after_response_created_reports_nothing() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test_with_render_tool(&server).await?;
    mount_exec_call(&server, FORWARD_PICTURE).await;
    let failed_request =
        responses::mount_sse_once(&server, sse(vec![ev_response_created("resp-failed")])).await;
    let retried_request = mount_final_answer(&server, "resp-2").await;
    let picture = png(16, 16)?;

    let reports = run_turn(&test, &picture).await?;

    for request in [&failed_request, &retried_request] {
        assert_eq!(
            exec_output_image_bytes(&request.single_request(), "call-1"),
            vec![picture.clone()]
        );
    }
    assert_eq!(
        without_item_ids(reports),
        vec![ModelInputImagesEvent {
            response_id: Some("resp-2".to_string()),
            images: vec![exec_image(sha256_hex(&picture), None)],
        }]
    );
    Ok(())
}

/// A provider that fails a request after `response.created` with a terminal error
/// (`context_length_exceeded`) never processed its input: nothing is reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_the_provider_rejects_after_response_created_reports_nothing() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test_with_render_tool(&server).await?;
    mount_exec_call(&server, FORWARD_PICTURE).await;
    let rejected_request = responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-rejected"),
            serde_json::json!({
                "type": "response.failed",
                "response": {
                    "id": "resp-rejected",
                    "error": {
                        "code": "context_length_exceeded",
                        "message": "Your input exceeds the context window of this model."
                    }
                }
            }),
        ]),
    )
    .await;
    let picture = png(16, 16)?;

    let reports = run_turn(&test, &picture).await?;

    assert_eq!(
        exec_output_image_bytes(&rejected_request.single_request(), "call-1"),
        vec![picture]
    );
    assert_eq!(reports, Vec::new());
    Ok(())
}

/// Output proves the input was consumed even when the stream then breaks: the request that
/// produced output reports the picture, and its retry, carrying it again, reports nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_before_a_broken_stream_reports_once() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let test = code_mode_test_with_render_tool(&server).await?;
    mount_exec_call(&server, FORWARD_PICTURE).await;
    let broken_request = responses::mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("resp-broken"),
            ev_message_item_added("msg-partial", ""),
            ev_output_text_delta("Looking at"),
        ]),
    )
    .await;
    let retried_request = mount_final_answer(&server, "resp-2").await;
    let picture = png(16, 16)?;

    let reports = run_turn(&test, &picture).await?;

    for request in [&broken_request, &retried_request] {
        assert_eq!(
            exec_output_image_bytes(&request.single_request(), "call-1"),
            vec![picture.clone()]
        );
    }
    assert_eq!(
        without_item_ids(reports),
        vec![ModelInputImagesEvent {
            response_id: Some("resp-broken".to_string()),
            images: vec![exec_image(sha256_hex(&picture), None)],
        }]
    );
    Ok(())
}

/// The websocket transport reports through the same path as HTTP: once, when the request after
/// the exec shows output, with that response's ID.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_websocket_transport_reports_a_forwarded_picture_once() -> Result<()> {
    skip_if_no_network!(Ok(()));
    // The builder's own thread and the thread with the tool each open a connection, in either
    // order; both get the same script, and the builder's thread only prewarms.
    let connection = || {
        vec![
            vec![ev_response_created("prewarm"), ev_completed("prewarm")],
            vec![
                ev_response_created("resp-1"),
                ev_custom_tool_call("call-1", "exec", FORWARD_PICTURE),
                ev_completed("resp-1"),
            ],
            vec![
                ev_response_created("resp-2"),
                ev_assistant_message("msg-final", "done"),
                ev_completed("resp-2"),
            ],
        ]
    };
    let server = responses::start_websocket_server(vec![connection(), connection()]).await;
    let base_test = code_mode_builder(/*forward*/ false)
        .build_with_websocket_server(&server)
        .await?;
    // Only the thread with the tool talks to the server from here on.
    base_test.codex.shutdown_and_wait().await?;
    let test = with_render_tool(base_test).await?;
    let picture = png(16, 16)?;

    let reports = run_turn(&test, &picture).await?;

    let requests = server
        .connections()
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let carried = requests
        .iter()
        .filter_map(|request| {
            request.body_json()["input"]
                .as_array()?
                .iter()
                .find(|item| {
                    item["type"] == "custom_tool_call_output" && item["call_id"] == "call-1"
                })
                .map(output_images)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        carried
            .iter()
            .map(|images| images
                .iter()
                .map(|(_, bytes)| bytes.clone())
                .collect::<Vec<_>>())
            .collect::<Vec<_>>(),
        vec![vec![picture.clone()]],
        "one request should carry the exec output with the picture"
    );
    assert_eq!(
        without_item_ids(reports),
        vec![ModelInputImagesEvent {
            response_id: Some("resp-2".to_string()),
            images: vec![exec_image(sha256_hex(&picture), None)],
        }]
    );
    server.shutdown().await;
    Ok(())
}
