//! Angelo fork: a full tool-calling turn through `codex app-server` on the native Gemini wire,
//! configured exactly as Angelo configures it (`wire_api = "gemini"`, the key in an
//! `x-goog-api-key` header taken from the child's environment, a 15-minute idle limit), against a
//! fake Gemini endpoint. No network and no real key.

use anyhow::Result;
use app_test_support::TestAppServer;
use app_test_support::to_response;
use codex_app_server_protocol::DynamicToolCallOutputContentItem;
use codex_app_server_protocol::DynamicToolCallResponse;
use codex_app_server_protocol::DynamicToolFunctionSpec;
use codex_app_server_protocol::DynamicToolSpec;
use codex_app_server_protocol::JSONRPCMessage;
use codex_app_server_protocol::JSONRPCResponse;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::ThreadTokenUsageUpdatedNotification;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::UserInput as V2UserInput;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::timeout;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::Request;
use wiremock::Respond;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;
use wiremock::matchers::query_param;

#[cfg(any(target_os = "macos", windows))]
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(60);
#[cfg(not(any(target_os = "macos", windows)))]
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(10);

const KEY_ENV: &str = "ANGELO_GEMINI_API_KEY";
/// Not a real key: the fake endpoint only checks that it arrives in Gemini's key header.
const FAKE_KEY: &str = "fake-gemini-key";

struct GeminiFixture {
    bodies: Vec<String>,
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
        match self.bodies.get(index) {
            Some(body) => ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body.clone()),
            None => ResponseTemplate::new(500).set_body_string("no more responses"),
        }
    }
}

fn sse(chunks: &[Value]) -> String {
    chunks
        .iter()
        .map(|chunk| format!("data: {chunk}\r\n\r\n"))
        .collect()
}

fn write_angelo_config(codex_home: &std::path::Path, server: &MockServer) -> std::io::Result<()> {
    std::fs::write(
        codex_home.join("config.toml"),
        format!(
            r#"
model = "gemini-4-carbon"
model_provider = "gemini_api"
model_reasoning_effort = "medium"
model_context_window = 1048576
approval_policy = "never"
sandbox_mode = "read-only"
web_search = "disabled"

[model_providers.gemini_api]
name = "Gemini API"
base_url = "{}/v1beta"
wire_api = "gemini"
env_http_headers = {{ "x-goog-api-key" = "{KEY_ENV}" }}
requires_openai_auth = false
supports_websockets = false
stream_idle_timeout_ms = 900000
"#,
            server.uri()
        ),
    )
}

#[tokio::test]
async fn app_server_runs_a_tool_calling_turn_on_the_gemini_wire() -> Result<()> {
    let server = MockServer::start().await;
    let requests = Arc::new(Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-4-carbon:streamGenerateContent"))
        .and(query_param("alt", "sse"))
        .respond_with(GeminiFixture {
            bodies: vec![
                sse(&[
                    json!({"responseId": "r1", "candidates": [{"content": {"role": "model", "parts": [
                        {"text": "**Checking the scene**", "thought": true}]}}]}),
                    json!({"responseId": "r1", "candidates": [{"content": {"role": "model", "parts": [
                        {"functionCall": {"id": "fc-1", "name": "get_scene", "args": {"depth": 1}},
                         "thoughtSignature": "SIG-A"}]}, "finishReason": "STOP"}],
                           "usageMetadata": {"promptTokenCount": 9000, "cachedContentTokenCount": 7700,
                                             "candidatesTokenCount": 20, "thoughtsTokenCount": 145,
                                             "totalTokenCount": 9165}}),
                ]),
                sse(&[
                    json!({"responseId": "r2", "candidates": [{"content": {"role": "model", "parts": [
                        {"text": "The scene has a cube."}]}, "finishReason": "STOP"}],
                           "usageMetadata": {"promptTokenCount": 9200, "cachedContentTokenCount": 8900,
                                             "candidatesTokenCount": 6, "totalTokenCount": 9206}}),
                ]),
            ],
            served: AtomicUsize::new(0),
            requests: Arc::clone(&requests),
        })
        .mount(&server)
        .await;

    let codex_home = TempDir::new()?;
    write_angelo_config(codex_home.path(), &server)?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .with_env_overrides(&[(KEY_ENV, Some(FAKE_KEY)), ("OPENAI_API_KEY", None)])
        .build()
        .await?;
    timeout(DEFAULT_READ_TIMEOUT, mcp.initialize()).await??;

    let thread_request = mcp
        .send_thread_start_request_with_auto_env(ThreadStartParams {
            dynamic_tools: Some(vec![DynamicToolSpec::Function(DynamicToolFunctionSpec {
                output_schema: None,
                name: "get_scene".to_string(),
                description: "Reads the Blender scene.".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {"depth": {"type": "integer"}},
                    "required": ["depth"],
                    "additionalProperties": false,
                }),
                defer_loading: false,
            })]),
            ..Default::default()
        })
        .await?;
    let thread_response: JSONRPCResponse = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_response_message(RequestId::Integer(thread_request)),
    )
    .await??;
    let ThreadStartResponse { thread, .. } = to_response(thread_response)?;

    let turn_request = mcp
        .send_turn_start_request(TurnStartParams {
            thread_id: thread.id.clone(),
            client_user_message_id: None,
            input: vec![V2UserInput::Text {
                text: "What is in the scene?".to_string(),
                text_elements: Vec::new(),
            }],
            ..Default::default()
        })
        .await?;
    let turn_response: JSONRPCResponse = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_response_message(RequestId::Integer(turn_request)),
    )
    .await??;
    let TurnStartResponse { turn } = to_response(turn_response)?;

    let request = timeout(
        DEFAULT_READ_TIMEOUT,
        mcp.read_stream_until_request_message(),
    )
    .await??;
    let ServerRequest::DynamicToolCall { request_id, params } = request else {
        panic!("expected a dynamic tool call, got {request:?}");
    };
    assert_eq!(params.turn_id, turn.id);
    assert_eq!(params.call_id, "fc-1");
    assert_eq!(params.tool, "get_scene");
    assert_eq!(params.arguments, json!({"depth": 1}));
    mcp.send_response(
        request_id,
        serde_json::to_value(DynamicToolCallResponse {
            content_items: vec![DynamicToolCallOutputContentItem::InputText {
                text: "1 cube".to_string(),
            }],
            success: true,
        })?,
    )
    .await?;

    let mut last_usage = None;
    loop {
        let JSONRPCMessage::Notification(notification) =
            timeout(DEFAULT_READ_TIMEOUT, mcp.read_next_message()).await??
        else {
            continue;
        };
        match notification.method.as_str() {
            "thread/tokenUsage/updated" => {
                let update: ThreadTokenUsageUpdatedNotification =
                    serde_json::from_value(notification.params.unwrap_or_default())?;
                last_usage = Some(update.token_usage.last);
            }
            "turn/completed" => break,
            _ => {}
        }
    }
    let last_usage = last_usage.expect("token usage reported");
    assert_eq!(last_usage.input_tokens, 9200);
    assert_eq!(last_usage.cached_input_tokens, 8900);
    assert_eq!(last_usage.output_tokens, 6);

    let requests = requests.lock().expect("requests lock").clone();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(
            request
                .headers
                .get("x-goog-api-key")
                .and_then(|value| value.to_str().ok()),
            Some(FAKE_KEY)
        );
        assert!(request.headers.get("authorization").is_none());
        assert!(!request.url.as_str().contains(FAKE_KEY), "never in the URL");
    }
    let second: Value = serde_json::from_slice(&requests[1].body)?;
    let contents = second["contents"].as_array().expect("contents");
    assert_eq!(
        &contents[contents.len() - 2..],
        &[
            json!({"role": "model", "parts": [
                {"functionCall": {"id": "fc-1", "name": "get_scene", "args": {"depth": 1}},
                 "thoughtSignature": "SIG-A"}]}),
            json!({"role": "user", "parts": [
                {"functionResponse": {"id": "fc-1", "name": "get_scene", "response": {"output": "1 cube"}}}]}),
        ]
    );
    assert_eq!(
        second["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "medium"
    );
    Ok(())
}
