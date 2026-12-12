use super::*;
use crate::gemini::tools::function_declarations;
use pretty_assertions::assert_eq;
use serde_json::json;

fn table() -> ToolTable {
    function_declarations(&[
        json!({"type": "function", "name": "get_scene", "description": "", "parameters": null}),
        json!({"type": "custom", "name": "exec", "description": "", "format": {"type": "text"}}),
        json!({"type": "namespace", "name": "mcp__blender__", "tools": [
            {"type": "function", "name": "render", "description": "", "parameters": null}]}),
    ])
    .1
}

/// A compact, comparable rendering of the events.
fn describe(events: &[ResponseEvent]) -> Vec<String> {
    events
        .iter()
        .map(|event| match event {
            ResponseEvent::Created { response_id } => format!("created {response_id:?}"),
            ResponseEvent::OutputItemAdded(item) => format!("added {}", item.item_type()),
            ResponseEvent::OutputTextDelta(delta) => format!("text {delta}"),
            ResponseEvent::ReasoningSummaryDelta { delta, .. } => format!("thought {delta}"),
            ResponseEvent::OutputItemDone(item) => format!(
                "done {}",
                serde_json::to_string(item).unwrap_or_else(|err| err.to_string())
            ),
            ResponseEvent::Completed {
                response_id,
                token_usage,
                ..
            } => format!("completed {response_id} {token_usage:?}"),
            other => format!("{other:?}"),
        })
        .collect()
}

fn run(chunks: &[Value]) -> Result<Vec<ResponseEvent>, ApiError> {
    let mut state = GeminiStreamState::new(table());
    let mut events = Vec::new();
    for chunk in chunks {
        events.extend(state.on_chunk(chunk)?);
    }
    events.extend(state.finish()?);
    Ok(events)
}

#[test]
fn thoughts_text_and_a_trailing_signature() {
    let events = run(&[
        json!({"responseId": "r1", "candidates": [{"content": {"role": "model", "parts": [
            {"text": "**Planning** the cube", "thought": true}]}}]}),
        json!({"responseId": "r1", "candidates": [{"content": {"role": "model", "parts": [
            {"text": "Here "}]}}]}),
        json!({"responseId": "r1", "candidates": [{"content": {"role": "model", "parts": [
            {"text": "it is.", "thoughtSignature": "SIG_T"}]}, "finishReason": "STOP"}],
               "usageMetadata": {"promptTokenCount": 100, "cachedContentTokenCount": 80,
                                 "candidatesTokenCount": 5, "thoughtsTokenCount": 20, "totalTokenCount": 125}}),
    ])
    .expect("stream succeeds");

    assert_eq!(
        describe(&events),
        vec![
            "created Some(\"r1\")".to_string(),
            "added reasoning".to_string(),
            "thought **Planning** the cube".to_string(),
            r#"done {"type":"reasoning","summary":[{"type":"summary_text","text":"**Planning** the cube"}],"content":null,"encrypted_content":null}"#.to_string(),
            "added message".to_string(),
            "text Here ".to_string(),
            "text it is.".to_string(),
            r#"done {"type":"message","role":"assistant","content":[{"type":"output_text","text":"Here it is."}]}"#.to_string(),
            r#"done {"type":"reasoning","summary":[],"content":null,"encrypted_content":"gemini-thought-signature:v1:previous:SIG_T"}"#.to_string(),
            format!(
                "completed r1 {:?}",
                Some(TokenUsage {
                    input_tokens: 100,
                    cached_input_tokens: 80,
                    cache_write_input_tokens: 0,
                    output_tokens: 25,
                    reasoning_output_tokens: 20,
                    total_tokens: 125,
                    codex_rollout_budget_units: None,
                })
            ),
        ]
    );
}

#[test]
fn calls_keep_their_kind_namespace_and_signature() {
    let events = run(&[
        json!({"responseId": "r2", "candidates": [{"content": {"role": "model", "parts": [
            {"text": "thinking", "thought": true},
            {"functionCall": {"id": "fc1", "name": "get_scene", "args": {"depth": 2}}, "thoughtSignature": "SIG_C"},
            {"functionCall": {"name": "mcp__blender__render", "args": {}}},
            {"functionCall": {"name": "exec", "args": {"input": "print(1)"}}}]},
            "finishReason": "STOP"}],
               "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 3, "totalTokenCount": 13}}),
    ])
    .expect("stream succeeds");

    assert_eq!(
        describe(&events)[1..6],
        [
            "added reasoning".to_string(),
            "thought thinking".to_string(),
            r#"done {"type":"reasoning","summary":[{"type":"summary_text","text":"thinking"}],"content":null,"encrypted_content":"gemini-thought-signature:v1:next:SIG_C"}"#.to_string(),
            r#"done {"type":"function_call","name":"get_scene","arguments":"{\"depth\":2}","call_id":"fc1"}"#.to_string(),
            r#"done {"type":"function_call","name":"render","namespace":"mcp__blender__","arguments":"{}","call_id":"gemini_call_r2_1"}"#.to_string(),
        ]
    );
    assert_eq!(
        describe(&events)[6],
        r#"done {"type":"custom_tool_call","call_id":"gemini_call_r2_2","name":"exec","input":"print(1)"}"#
    );
}

#[test]
fn a_signed_call_without_thoughts_gets_its_own_signature_item() {
    let events = run(&[json!({"candidates": [{"content": {"parts": [
        {"text": "I'll look."},
        {"functionCall": {"name": "get_scene", "args": {}}, "thoughtSignature": "SIG"}]},
        "finishReason": "STOP"}]})])
    .expect("stream succeeds");
    let described = describe(&events);
    assert_eq!(
        described[1..],
        [
            "added message".to_string(),
            "text I'll look.".to_string(),
            r#"done {"type":"message","role":"assistant","content":[{"type":"output_text","text":"I'll look."}]}"#.to_string(),
            r#"done {"type":"reasoning","summary":[],"content":null,"encrypted_content":"gemini-thought-signature:v1:next:SIG"}"#.to_string(),
            r#"done {"type":"function_call","name":"get_scene","arguments":"{}","call_id":"gemini_call_response_1"}"#.to_string(),
            "completed gemini-response None".to_string(),
        ]
    );
}

#[test]
fn a_signature_only_part_signs_the_part_before_it() {
    let events = run(&[
        json!({"candidates": [{"content": {"parts": [{"functionCall": {"name": "get_scene", "args": {}}}]}}]}),
        json!({"candidates": [{"content": {"parts": [{"text": "", "thoughtSignature": "LATE"}]},
                               "finishReason": "STOP"}]}),
    ])
    .expect("stream succeeds");
    assert_eq!(
        describe(&events)[2],
        r#"done {"type":"reasoning","summary":[],"content":null,"encrypted_content":"gemini-thought-signature:v1:previous:LATE"}"#
    );
}

#[test]
fn round_trips_through_the_request_builder() {
    use crate::gemini::request::build_request;
    let events = run(&[json!({"responseId": "r9", "candidates": [{"content": {"parts": [
        {"text": "plan", "thought": true},
        {"functionCall": {"id": "f1", "name": "get_scene", "args": {"depth": 1}}, "thoughtSignature": "S1"}]},
        "finishReason": "STOP"}]})])
    .expect("stream succeeds");
    let mut input = vec![ResponseItem::Message {
        encrypted_content: None,
        status: None,
        id: None,
        role: "user".to_string(),
        content: vec![ContentItem::InputText {
            text: "go".to_string(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }];
    input.extend(events.into_iter().filter_map(|event| match event {
        ResponseEvent::OutputItemDone(item) => Some(item),
        _ => None,
    }));
    let raw = serde_json::value::to_raw_value(&json!([
        {"type": "function", "name": "get_scene", "description": "", "parameters": null}]))
    .expect("tools encode");
    let request = crate::common::ResponsesApiRequest {
        model: "gemini-4-carbon".to_string(),
        stream: true,
        service_tier: None,
        input,
        tools: Some(crate::common::ResponsesApiTools::from(
            std::sync::Arc::from(raw),
        )),
        tool_choice: "auto".to_string(),
        parallel_tool_calls: false,
        reasoning: None,
        store: false,
        stream_options: None,
        include: Vec::new(),
        prompt_cache_key: None,
        prompt_cache_options: None,
        text: None,
        client_metadata: None,
        access_programs: None,
        request_country: Default::default(),
    };
    let body = build_request(&request).expect("request builds").body;
    assert_eq!(
        body["contents"][1],
        json!({"role": "model", "parts": [
            {"functionCall": {"id": "f1", "name": "get_scene", "args": {"depth": 1}}, "thoughtSignature": "S1"}]})
    );
}

#[test]
fn finish_reasons_map_to_codex_errors() {
    let finish = |reason: &str| {
        run(&[
            json!({"responseId": "rx", "candidates": [{"content": {"parts": [{"text": "partial"}]},
                                                         "finishReason": reason,
                                                         "finishMessage": "detail"}],
                     "usageMetadata": {"promptTokenCount": 1}}),
        ])
    };
    assert!(matches!(
        finish("MAX_TOKENS"),
        Err(ApiError::ResponseIncomplete(incomplete)) if incomplete.reason == "max_output_tokens"
            && incomplete.response_id.as_deref() == Some("rx")
    ));
    assert!(matches!(finish("SAFETY"), Err(ApiError::ContentFilter)));
    assert!(matches!(
        finish("MALFORMED_FUNCTION_CALL"),
        Err(ApiError::Stream(message)) if message.contains("MALFORMED_FUNCTION_CALL") && message.contains("detail")
    ));
}

#[test]
fn a_stream_cut_before_the_end_is_an_error() {
    let result = run(&[json!({"candidates": [{"content": {"parts": [{"text": "par"}]}}]})]);
    assert!(
        matches!(result, Err(ApiError::Stream(message)) if message.contains("before Gemini finished"))
    );
}

#[test]
fn errors_and_blocked_prompts_end_the_stream() {
    let mut state = GeminiStreamState::new(table());
    let error = state
        .on_chunk(
            &json!({"error": {"code": 503, "status": "UNAVAILABLE", "message": "overloaded"}}),
        )
        .expect_err("error chunk");
    assert!(matches!(error, ApiError::ServerOverloaded { .. }));

    let mut state = GeminiStreamState::new(table());
    let error = state
        .on_chunk(&json!({"promptFeedback": {"blockReason": "PROHIBITED_CONTENT"}}))
        .expect_err("blocked prompt");
    assert!(
        matches!(error, ApiError::InvalidPrompt { message } if message.contains("PROHIBITED_CONTENT"))
    );
}

#[test]
fn usage_counts_tool_prompt_tokens_as_input() {
    assert_eq!(
        token_usage(
            &json!({"promptTokenCount": 10, "toolUsePromptTokenCount": 5,
                            "candidatesTokenCount": 2})
        ),
        TokenUsage {
            input_tokens: 15,
            cached_input_tokens: 0,
            cache_write_input_tokens: 0,
            output_tokens: 2,
            reasoning_output_tokens: 0,
            total_tokens: 17,
            codex_rollout_budget_units: None,
        }
    );
}
