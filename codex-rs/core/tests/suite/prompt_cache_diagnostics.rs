#![cfg(not(target_os = "windows"))]

use codex_core::TurnInputRequest;
use codex_login::CodexAuth;
use codex_model_provider_info::ModelProviderCapabilities;
use codex_protocol::protocol::EventMsg;
use codex_protocol::user_input::UserInput;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;

fn diagnostics() -> Value {
    json!({
        "type": "cache_miss",
        "reason": "tools_changed",
        "comparison_reusable_tokens": 5629,
        "cache_missed_tokens": 5629
    })
}

/// Two turns of one thread; returns each request's `prompt_cache_options` and each response's
/// `prompt_cache_diagnostics` as `rawResponse/completed` carries them.
async fn two_turns(
    chatgpt_auth: bool,
    custom_provider: Option<Option<bool>>,
) -> anyhow::Result<(Vec<Option<Value>>, Vec<Option<Value>>)> {
    let server = start_mock_server().await;
    let mut completed = ev_completed("resp-2");
    completed["response"]["prompt_cache_diagnostics"] = diagnostics();
    let request_log = mount_sse_sequence(
        &server,
        vec![
            sse(vec![ev_response_created("resp-1"), ev_completed("resp-1")]),
            sse(vec![ev_response_created("resp-2"), completed]),
        ],
    )
    .await;

    let mut builder = test_codex();
    if chatgpt_auth {
        builder = builder.with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    }
    let base_url = format!("{}/v1", server.uri());
    let mut builder = builder.with_config(move |config| {
        if let Some(prompt_cache_diagnostics) = custom_provider {
            config.model_provider.name = "Gateway".to_string();
            config.model_provider.base_url = Some(base_url);
            config.model_provider.capabilities =
                prompt_cache_diagnostics.map(|prompt_cache_diagnostics| {
                    ModelProviderCapabilities {
                        prompt_cache_diagnostics: Some(prompt_cache_diagnostics),
                        ..Default::default()
                    }
                });
        }
    });
    let codex = builder.build(&server).await?.codex;

    let mut reported = Vec::new();
    for text in ["first", "second"] {
        codex
            .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
                text: text.into(),
                text_elements: Vec::new(),
            }]))
            .await?;
        let event =
            wait_for_event(&codex, |ev| matches!(ev, EventMsg::RawResponseCompleted(_))).await;
        if let EventMsg::RawResponseCompleted(event) = event {
            reported.push(
                event
                    .usage_metadata
                    .and_then(|metadata| metadata.prompt_cache_diagnostics),
            );
        }
        wait_for_event(&codex, |ev| matches!(ev, EventMsg::TurnComplete(_))).await;
    }
    let sent = request_log
        .requests()
        .iter()
        .map(|request| request.body_json().get("prompt_cache_options").cloned())
        .collect();
    Ok((sent, reported))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn declared_provider_compares_each_request_with_the_previous_response() -> anyhow::Result<()>
{
    skip_if_no_network!(Ok(()));

    let (sent, reported) = two_turns(/*chatgpt_auth*/ false, Some(Some(true))).await?;

    assert_eq!(
        sent,
        vec![None, Some(json!({"comparison_response_id": "resp-1"}))]
    );
    assert_eq!(reported, vec![None, Some(diagnostics())]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn platform_responses_api_asks_by_default_and_codex_backend_does_not() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    let (sent, _) = two_turns(/*chatgpt_auth*/ false, None).await?;
    assert_eq!(
        sent,
        vec![None, Some(json!({"comparison_response_id": "resp-1"}))]
    );

    let (sent, reported) = two_turns(/*chatgpt_auth*/ true, None).await?;
    assert_eq!(sent, vec![None, None]);
    // A response that carries diagnostics anyway is still reported as received.
    assert_eq!(reported, vec![None, Some(diagnostics())]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_provider_never_asks_unless_it_declares_the_capability() -> anyhow::Result<()> {
    skip_if_no_network!(Ok(()));

    for capability in [None, Some(false)] {
        let (sent, _) = two_turns(/*chatgpt_auth*/ false, Some(capability)).await?;
        assert_eq!(sent, vec![None, None]);
    }
    Ok(())
}
