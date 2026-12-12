//! Angelo fork: the native Gemini wire (`wire_api = "gemini"`) end to end, against a fake Gemini
//! endpoint. A full tool-calling turn runs through Codex's unchanged agent loop: the model's
//! function call reaches the host as a dynamic tool call, the host's answer goes back to Gemini as
//! a `functionResponse` with the call's thought signature, and the model's reply ends the turn.

use anyhow::Result;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::WireApi;
use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolResponse;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::user_input::UserInput;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::TestCodexBuilder;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::Request;
use wiremock::Respond;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;
use wiremock::matchers::query_param;

const MODEL: &str = "gemini-4-carbon";
const STREAM_PATH: &str = "/v1beta/models/gemini-4-carbon:streamGenerateContent";
/// Not a real key: the fake endpoint only checks that it arrives in Gemini's key header.
const FAKE_KEY: &str = "fake-gemini-key";

/// Serves canned responses in order and records every request it is sent.
struct GeminiFixture {
    responses: Vec<ResponseTemplate>,
    served: AtomicUsize,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Respond for GeminiFixture {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        self.requests
            .lock()
            .expect("requests lock")
            .push(request.clone());
        let index = self.served.fetch_add(1, Ordering::SeqCst);
        self.responses
            .get(index)
            .cloned()
            .unwrap_or_else(|| ResponseTemplate::new(500).set_body_string("no more responses"))
    }
}

fn sse(chunks: &[Value]) -> ResponseTemplate {
    let body: String = chunks
        .iter()
        .map(|chunk| format!("data: {chunk}\r\n\r\n"))
        .collect();
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

async fn mount_gemini(
    server: &MockServer,
    responses: Vec<ResponseTemplate>,
) -> Arc<Mutex<Vec<Request>>> {
    let requests = Arc::new(Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .and(path(STREAM_PATH))
        .and(query_param("alt", "sse"))
        .respond_with(GeminiFixture {
            responses,
            served: AtomicUsize::new(0),
            requests: Arc::clone(&requests),
        })
        .mount(server)
        .await;
    requests
}

fn gemini_provider(server: &MockServer) -> ModelProviderInfo {
    ModelProviderInfo {
        name: "Gemini API".to_string(),
        base_url: Some(format!("{}/v1beta", server.uri())),
        // A personal key as Angelo sends it: Gemini's key header (static here, so the test does
        // not touch the environment; Angelo uses `env_http_headers`).
        http_headers: Some(std::collections::HashMap::from([(
            "x-goog-api-key".to_string(),
            FAKE_KEY.into(),
        )])),
        wire_api: WireApi::Gemini,
        requires_openai_auth: false,
        supports_websockets: false,
        ..Default::default()
    }
}

fn gemini_builder(server: &MockServer) -> TestCodexBuilder {
    let provider = gemini_provider(server);
    test_codex().with_model(MODEL).with_config(move |config| {
        config.model_provider_id = "gemini_api".to_string();
        config.model_provider = provider.clone();
        // As Angelo passes it: a named entry, which a resumed thread looks up again.
        config
            .model_providers
            .insert("gemini_api".to_string(), provider);
        config.base_instructions = Some("Gemini wire test instructions".to_string());
    })
}

/// A thread with one dynamic tool, `lookup`.
async fn tool_thread(mut test: TestCodex) -> Result<TestCodex> {
    let thread = test
        .thread_manager
        .start_thread(StartThreadOptions {
            dynamic_tools: vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
                output_schema: None,
                name: "lookup".to_string(),
                description: "Look up a record by ID.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {"id": {"type": "integer"}},
                    "required": ["id"],
                    "additionalProperties": false,
                }),
                defer_loading: false,
            })],
            ..StartThreadOptions::new(test.config.clone())
        })
        .await?;
    test.codex = thread.thread;
    test.session_configured = thread.session_configured;
    Ok(test)
}

async fn gemini_codex(server: &MockServer) -> Result<TestCodex> {
    tool_thread(gemini_builder(server).build_with_auto_env(server).await?).await
}

async fn wait_turn_complete(test: &TestCodex) {
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
}

fn text_reply(response_id: &str, text: &str) -> ResponseTemplate {
    sse(&[
        json!({"responseId": response_id, "candidates": [{"content": {"role": "model", "parts": [
        {"text": text}]}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 2, "totalTokenCount": 12}}),
    ])
}

fn call_reply(response_id: &str, call_id: &str, signature: &str) -> ResponseTemplate {
    sse(&[
        json!({"responseId": response_id, "candidates": [{"content": {"role": "model", "parts": [
        {"functionCall": {"id": call_id, "name": "lookup", "args": {"id": 7}},
         "thoughtSignature": signature}]}, "finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 2, "totalTokenCount": 12}}),
    ])
}

async fn start_turn(test: &TestCodex, text: &str) -> Result<()> {
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: text.to_string(),
            text_elements: Vec::new(),
        }]))
        .await?;
    Ok(())
}

fn body(request: &Request) -> Value {
    serde_json::from_slice(&request.body).expect("Gemini request body is JSON")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_calling_turn_round_trips_through_the_gemini_wire() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let requests = mount_gemini(
        &server,
        vec![
            sse(&[
                json!({"responseId": "resp-1", "candidates": [{"content": {"role": "model", "parts": [
                    {"text": "**Finding the record**", "thought": true}]}}]}),
                json!({"responseId": "resp-1", "candidates": [{"content": {"role": "model", "parts": [
                    {"functionCall": {"id": "fc-1", "name": "lookup", "args": {"id": 7}},
                     "thoughtSignature": "SIG-1"}]}, "finishReason": "STOP"}],
                       "usageMetadata": {"promptTokenCount": 5000, "cachedContentTokenCount": 4300,
                                         "candidatesTokenCount": 12, "thoughtsTokenCount": 40,
                                         "totalTokenCount": 5052}}),
            ]),
            sse(&[
                json!({"responseId": "resp-2", "candidates": [{"content": {"role": "model", "parts": [
                    {"text": "Record 7 "}]}}]}),
                json!({"responseId": "resp-2", "candidates": [{"content": {"role": "model", "parts": [
                    {"text": "is here.", "thoughtSignature": "SIG-2"}]}, "finishReason": "STOP"}],
                       "usageMetadata": {"promptTokenCount": 5100, "cachedContentTokenCount": 5000,
                                         "candidatesTokenCount": 4, "totalTokenCount": 5104}}),
            ]),
        ],
    )
    .await;
    let test = gemini_codex(&server).await?;

    start_turn(&test, "Find record 7").await?;
    let EventMsg::DynamicToolCallRequest(call) = wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::DynamicToolCallRequest(_))
    })
    .await
    else {
        unreachable!("predicate guarantees a dynamic tool call");
    };
    assert_eq!(call.call_id, "fc-1");
    assert_eq!(call.tool, "lookup");
    assert_eq!(call.arguments, json!({"id": 7}));
    test.codex
        .submit(Op::DynamicToolResponse {
            id: call.call_id.clone(),
            response: DynamicToolResponse {
                content_items: vec![DynamicToolCallOutputContentItem::InputText {
                    text: "record 7 found".to_string(),
                }],
                success: true,
            },
        })
        .await?;

    let mut agent_messages = Vec::new();
    let mut cached_input_tokens = Vec::new();
    wait_for_event(&test.codex, |event| {
        match event {
            EventMsg::AgentMessage(message) => agent_messages.push(message.message.clone()),
            EventMsg::TokenCount(count) => {
                if let Some(info) = &count.info {
                    cached_input_tokens.push(info.last_token_usage.cached_input_tokens);
                }
            }
            _ => {}
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(agent_messages, vec!["Record 7 is here.".to_string()]);
    assert_eq!(cached_input_tokens.last(), Some(&5000));

    let requests = requests.lock().expect("requests lock").clone();
    assert_eq!(requests.len(), 2, "one request per model step, no retries");
    for request in &requests {
        assert_eq!(
            request
                .headers
                .get("x-goog-api-key")
                .and_then(|value| value.to_str().ok()),
            Some(FAKE_KEY)
        );
        assert!(request.headers.get("authorization").is_none());
    }

    let first = body(&requests[0]);
    let system = first["systemInstruction"]["parts"]
        .as_array()
        .expect("system instruction parts");
    assert!(
        system
            .iter()
            .any(|part| part["text"].as_str() == Some("Gemini wire test instructions")),
        "{system:?}"
    );
    let declarations = first["tools"][0]["functionDeclarations"]
        .as_array()
        .expect("function declarations");
    let lookup = declarations
        .iter()
        .find(|declaration| declaration["name"] == "lookup")
        .expect("the dynamic tool is declared");
    assert_eq!(
        lookup["parametersJsonSchema"]["properties"]["id"],
        json!({"type": "integer"})
    );
    assert_eq!(
        first["generationConfig"]["thinkingConfig"]["thinkingLevel"], "medium",
        "Carbon's catalog default effort"
    );

    // The second request replays the first step exactly as Gemini wrote it, signature included,
    // followed by the host's answer.
    let second = body(&requests[1]);
    let contents = second["contents"].as_array().expect("contents");
    let tail = &contents[contents.len() - 2..];
    assert_eq!(
        tail,
        &[
            json!({"role": "model", "parts": [
                {"functionCall": {"id": "fc-1", "name": "lookup", "args": {"id": 7}},
                 "thoughtSignature": "SIG-1"}]}),
            json!({"role": "user", "parts": [
                {"functionResponse": {"id": "fc-1", "name": "lookup",
                                      "response": {"output": "record 7 found"}}}]}),
        ]
    );
    assert_eq!(
        serde_json::to_string(&first["systemInstruction"])?,
        serde_json::to_string(&second["systemInstruction"])?,
        "the cached prefix stays byte-identical"
    );
    assert_eq!(first["tools"], second["tools"]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_throttle_429_ends_the_turn_as_codexs_unretried_429_without_a_resend() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let requests = mount_gemini(
        &server,
        vec![ResponseTemplate::new(429).set_body_json(json!({"error": {
            "code": 429,
            "status": "RESOURCE_EXHAUSTED",
            "message": "Resource has been exhausted (e.g. check quota).",
            "details": [{"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "1s"}],
        }}))],
    )
    .await;
    let test = gemini_codex(&server).await?;

    start_turn(&test, "hello").await?;
    let mut error_info = None;
    wait_for_event(&test.codex, |event| {
        if let EventMsg::Error(error) = event {
            error_info = error.codex_error_info.clone();
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    // Reported exactly as Codex reports a Responses 429 it did not retry, so a host's resend
    // rule treats both wires alike.
    assert_eq!(
        error_info,
        Some(CodexErrorInfo::ResponseTooManyFailedAttempts {
            http_status_code: Some(429)
        })
    );
    assert_eq!(requests.lock().expect("requests lock").len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cached_prefix_is_identical_across_turns_and_threads() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let requests = mount_gemini(
        &server,
        vec![
            text_reply("a1", "one"),
            text_reply("a2", "two"),
            text_reply("b1", "three"),
        ],
    )
    .await;
    let first = gemini_codex(&server).await?;
    start_turn(&first, "first turn").await?;
    wait_turn_complete(&first).await;
    start_turn(&first, "second turn").await?;
    wait_turn_complete(&first).await;
    // A second thread of the same app with the same configuration.
    let second = tool_thread(first).await?;
    start_turn(&second, "another thread").await?;
    wait_turn_complete(&second).await;

    let requests = requests.lock().expect("requests lock").clone();
    assert_eq!(requests.len(), 3);
    let prefixes: Vec<String> = requests
        .iter()
        .map(|request| {
            let body = body(request);
            serde_json::to_string(&(&body["systemInstruction"], &body["tools"]))
                .expect("prefix encodes")
        })
        .collect();
    assert!(prefixes[0].contains("Gemini wire test instructions"));
    assert_eq!(prefixes[0], prefixes[1], "across turns");
    assert_eq!(prefixes[0], prefixes[2], "across threads");
    for request in &requests {
        let body = body(request);
        let system = serde_json::to_string(&body["systemInstruction"])?;
        assert!(
            !system.contains("first turn") && !system.contains("environment_context"),
            "per-turn context stays in contents: {system}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thought_signatures_survive_a_rollout_resume() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let requests = mount_gemini(
        &server,
        vec![
            call_reply("r1", "fc-1", "SIG-CALL"),
            sse(&[
                json!({"responseId": "r2", "candidates": [{"content": {"role": "model", "parts": [
                {"text": "Found it.", "thoughtSignature": "SIG-TEXT"}]}, "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 10, "totalTokenCount": 10}}),
            ]),
            text_reply("r3", "Still here."),
        ],
    )
    .await;
    // The builder's own thread, so the harness can resume it from its rollout. It declares no
    // `lookup`, so Codex answers the call itself (an unknown-tool error): still a full round trip.
    let test = gemini_builder(&server).build_with_auto_env(&server).await?;
    start_turn(&test, "find record 7").await?;
    wait_turn_complete(&test).await;

    // A fresh builder: the harness applies a builder's config once.
    let resumed = gemini_builder(&server)
        .restart_with_auto_env(&server, &test)
        .await?;
    start_turn(&resumed, "and now?").await?;
    let mut errors = Vec::new();
    wait_for_event(&resumed.codex, |event| {
        if let EventMsg::Error(error) = event {
            errors.push(error.message.clone());
        }
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(errors, Vec::<String>::new());

    let requests = requests.lock().expect("requests lock").clone();
    assert_eq!(requests.len(), 3);
    let after_resume = body(&requests[2]);
    let model_parts: Vec<&Value> = after_resume["contents"]
        .as_array()
        .expect("contents")
        .iter()
        .filter(|content| content["role"] == "model")
        .flat_map(|content| content["parts"].as_array().into_iter().flatten())
        .collect();
    assert_eq!(
        model_parts,
        vec![
            &json!({"functionCall": {"id": "fc-1", "name": "lookup", "args": {"id": 7}},
                    "thoughtSignature": "SIG-CALL"}),
            &json!({"text": "Found it.", "thoughtSignature": "SIG-TEXT"}),
        ]
    );
    Ok(())
}
