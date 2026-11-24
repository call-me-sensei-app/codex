use super::*;
use crate::common::ResponsesApiTools;
use crate::provider::RetryConfig;
use bytes::Bytes;
use codex_client::Request;
use codex_client::RequestBody;
use codex_client::Response;
use codex_client::StreamResponse;
use codex_client::TransportError;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use futures::StreamExt;
use http::StatusCode;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::sync::Mutex;
use std::time::Duration;

/// Records the request it is sent and answers with a fixed response.
#[derive(Clone)]
struct FixtureTransport {
    status: StatusCode,
    body: String,
    sent: Arc<Mutex<Vec<Request>>>,
}

impl HttpTransport for FixtureTransport {
    async fn execute(&self, _req: Request) -> Result<Response, TransportError> {
        Err(TransportError::Build("execute should not run".to_string()))
    }

    async fn stream(&self, req: Request) -> Result<StreamResponse, TransportError> {
        self.sent.lock().expect("lock").push(req);
        if !self.status.is_success() {
            return Err(TransportError::Http {
                status: self.status,
                url: None,
                headers: None,
                body: Some(self.body.clone()),
                retry_after: None,
            });
        }
        let stream = futures::stream::iter(vec![Ok::<Bytes, TransportError>(Bytes::from(
            self.body.clone(),
        ))]);
        Ok(StreamResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            bytes: Box::pin(stream),
        })
    }
}

struct KeyAuth;

impl crate::AuthProvider for KeyAuth {
    fn add_auth_headers(&self, headers: &mut HeaderMap) -> Result<(), crate::AuthError> {
        headers.insert(GEMINI_API_KEY_HEADER, HeaderValue::from_static("test-key"));
        Ok(())
    }
}

fn provider() -> Provider {
    Provider {
        name: "Gemini API".to_string(),
        base_url: "https://generativelanguage.googleapis.com/v1beta/".to_string(),
        query_params: None,
        headers: HeaderMap::new(),
        retry: RetryConfig {
            max_attempts: 0,
            base_delay: Duration::from_millis(1),
            retry_429: false,
            retry_5xx: false,
            retry_transport: false,
        },
        stream_idle_timeout: Duration::from_secs(5),
    }
}

fn request() -> ResponsesApiRequest {
    let raw = serde_json::value::to_raw_value(&json!([
        {"type": "function", "name": "get_scene", "description": "", "parameters": null}]))
    .expect("tools encode");
    ResponsesApiRequest {
        model: "gemini-4-carbon".to_string(),
        stream: true,
        service_tier: None,
        input: vec![ResponseItem::Message {
            encrypted_content: None,
            status: None,
            id: None,
            role: "user".to_string(),
            content: vec![ContentItem::InputText {
                text: "hi".to_string(),
            }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }],
        tools: Some(ResponsesApiTools::from(Arc::from(raw))),
        tool_choice: "auto".to_string(),
        parallel_tool_calls: false,
        reasoning: None,
        store: false,
        stream_options: None,
        include: Vec::new(),
        prompt_cache_key: Some("ignored".to_string()),
        prompt_cache_options: None,
        text: None,
        client_metadata: None,
        access_programs: None,
        request_country: Default::default(),
    }
}

fn client(
    status: StatusCode,
    body: String,
) -> (GeminiClient<FixtureTransport>, Arc<Mutex<Vec<Request>>>) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let transport = FixtureTransport {
        status,
        body,
        sent: Arc::clone(&sent),
    };
    (
        GeminiClient::new(transport, provider(), Arc::new(KeyAuth)),
        sent,
    )
}

fn sse(chunks: &[Value]) -> String {
    chunks
        .iter()
        .map(|chunk| format!("data: {chunk}\r\n\r\n"))
        .collect()
}

#[tokio::test]
async fn posts_to_the_streaming_endpoint_with_the_key_and_streams_events() {
    let (client, sent) = client(
        StatusCode::OK,
        sse(&[
            json!({"responseId": "r1", "candidates": [{"content": {"parts": [{"text": "Hel"}]}}]}),
            json!({"responseId": "r1", "candidates": [{"content": {"parts": [{"text": "lo"}]},
                                                        "finishReason": "STOP"}],
                   "usageMetadata": {"promptTokenCount": 4, "candidatesTokenCount": 2, "totalTokenCount": 6}}),
        ]),
    );
    let mut options = ResponsesOptions::default();
    options.extra_headers.insert(
        "x-codex-turn-state",
        HeaderValue::from_static("secret-route"),
    );
    options.thread_id = Some("thread-1".to_string());

    let mut stream = client
        .stream_request(request(), options)
        .await
        .expect("stream starts");
    let mut texts = Vec::new();
    let mut completed = None;
    while let Some(event) = stream.next().await {
        match event.expect("event") {
            ResponseEvent::OutputTextDelta(delta) => texts.push(delta),
            ResponseEvent::Completed {
                response_id,
                token_usage,
                ..
            } => completed = Some((response_id, token_usage.map(|usage| usage.total_tokens))),
            _ => {}
        }
    }
    assert_eq!(texts, vec!["Hel".to_string(), "lo".to_string()]);
    assert_eq!(completed, Some(("r1".to_string(), Some(6))));

    let sent = sent.lock().expect("lock");
    assert_eq!(sent.len(), 1, "no retries");
    let request = &sent[0];
    assert_eq!(request.method, Method::POST);
    assert_eq!(
        request.url,
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse"
    );
    assert_eq!(
        request.headers.get(GEMINI_API_KEY_HEADER),
        Some(&HeaderValue::from_static("test-key"))
    );
    assert_eq!(
        request.headers.get(http::header::ACCEPT),
        Some(&HeaderValue::from_static("text/event-stream"))
    );
    assert!(request.headers.get("x-codex-turn-state").is_none());
    assert!(request.headers.get("x-client-request-id").is_none());
    assert!(request.headers.get(http::header::AUTHORIZATION).is_none());
    let Some(RequestBody::EncodedJson(body)) = &request.body else {
        panic!("expected an encoded JSON body");
    };
    let body: Value = serde_json::from_slice(body.as_bytes()).expect("json body");
    assert_eq!(
        body,
        json!({
            "tools": [{"functionDeclarations": [{"name": "get_scene", "description": ""}]}],
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}]
        })
    );
}

#[tokio::test]
async fn http_errors_arrive_as_codex_error_kinds() {
    let (client, sent) = client(
        StatusCode::TOO_MANY_REQUESTS,
        json!({"error": {"code": 429, "status": "RESOURCE_EXHAUSTED", "message": "slow down"}})
            .to_string(),
    );
    let error = client
        .stream_request(request(), ResponsesOptions::default())
        .await
        .err()
        .expect("429 fails");
    assert!(
        matches!(&error, ApiError::Transport(TransportError::Http { status, .. })
            if *status == StatusCode::TOO_MANY_REQUESTS),
        "{error:?}"
    );
    assert_eq!(sent.lock().expect("lock").len(), 1);
}

#[tokio::test]
async fn an_idle_stream_times_out() {
    struct SilentTransport;
    impl HttpTransport for SilentTransport {
        async fn execute(&self, _req: Request) -> Result<Response, TransportError> {
            Err(TransportError::Build("unused".to_string()))
        }
        async fn stream(&self, _req: Request) -> Result<StreamResponse, TransportError> {
            Ok(StreamResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                bytes: Box::pin(futures::stream::pending()),
            })
        }
    }
    let mut provider = provider();
    provider.stream_idle_timeout = Duration::from_millis(20);
    let client = GeminiClient::new(SilentTransport, provider, Arc::new(KeyAuth));
    let mut stream = client
        .stream_request(request(), ResponsesOptions::default())
        .await
        .expect("stream starts");
    let event = stream.next().await.expect("an event");
    assert!(
        matches!(&event, Err(ApiError::Stream(message)) if message.contains("idle timeout")),
        "{event:?}"
    );
}

/// Angelo fork: Gemini sends its response headers with its first output, so a request whose response
/// never starts is bounded by the stream idle limit too, with the same retryable error kind (on virtual
/// time: the real 360 s limit).
#[tokio::test(start_paused = true)]
async fn a_response_that_never_starts_times_out() {
    struct NeverAnswers;
    impl HttpTransport for NeverAnswers {
        async fn execute(&self, _req: Request) -> Result<Response, TransportError> {
            Err(TransportError::Build("unused".to_string()))
        }
        async fn stream(&self, _req: Request) -> Result<StreamResponse, TransportError> {
            futures::future::pending().await
        }
    }
    let mut provider = provider();
    provider.stream_idle_timeout = Duration::from_secs(360);
    let client = GeminiClient::new(NeverAnswers, provider, Arc::new(KeyAuth));
    let started = tokio::time::Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_secs(3600),
        client.stream_request(request(), ResponsesOptions::default()),
    )
    .await;
    let Ok(result) = outcome else {
        panic!("the request waited an hour for a response that never started");
    };
    let error = result.err().expect("a response that never starts fails");
    assert!(
        matches!(&error, ApiError::Stream(message) if message.contains("no response")),
        "{error:?}"
    );
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_secs(360) && waited < Duration::from_secs(361),
        "{waited:?}"
    );
}
