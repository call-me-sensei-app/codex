use super::*;
use codex_protocol::models::ContentItem;
use pretty_assertions::assert_eq;
use serde_json::json;

fn text(text: &str) -> ContentItem {
    ContentItem::InputText {
        text: text.to_string(),
    }
}

fn message(role: &str, content: Vec<ContentItem>) -> ResponseItem {
    ResponseItem::Message {
        encrypted_content: None,
        status: None,
        id: None,
        role: role.to_string(),
        content,
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

fn opening() -> Vec<ResponseItem> {
    vec![
        ResponseItem::AdditionalTools {
            id: None,
            role: "developer".to_string(),
            tools: vec![json!({"type": "function", "name": "lookup"})],
        },
        message("developer", vec![text("instructions")]),
        message("developer", vec![text("mode"), text("role")]),
        message("user", vec![text("<environment_context/>")]),
        message("user", vec![text("make a cube")]),
    ]
}

fn request(input: Vec<ResponseItem>, ttl: Option<&str>) -> ResponsesApiRequest {
    ResponsesApiRequest {
        model: "gpt-6.1-sol".to_string(),
        stream: true,
        service_tier: None,
        input,
        tools: None,
        tool_choice: "auto".to_string(),
        parallel_tool_calls: true,
        reasoning: None,
        store: false,
        stream_options: None,
        include: vec!["reasoning.encrypted_content".to_string()],
        prompt_cache_key: Some("thread".to_string()),
        text: None,
        client_metadata: None,
        access_programs: None,
        prompt_cache_options: None,
        prompt_cache_breakpoint: ttl.map(|ttl| StaticPrefixBreakpoint {
            ttl: ttl.to_string(),
        }),
    }
}

fn wire(request: &ResponsesApiRequest) -> Value {
    serde_json::to_value(ResponseCreateWsRequest::from(request)).expect("wire request")
}

#[test]
fn without_a_breakpoint_the_wire_form_is_the_request_s_own_serialization() {
    let request = request(opening(), None);
    let own = serde_json::to_string(&request).expect("request");
    let on_the_wire =
        serde_json::to_string(&ResponseCreateWsRequest::from(&request)).expect("wire");
    assert_eq!(on_the_wire, own, "same bytes, same key order");
}

#[test]
fn the_breakpoint_lands_on_the_last_block_of_the_leading_developer_run_only() {
    let mut expected = serde_json::to_value(request(opening(), None)).expect("request");
    expected["input"][2]["content"][1]["prompt_cache_breakpoint"] =
        json!({"mode": "explicit", "ttl": "12h"});
    assert_eq!(wire(&request(opening(), Some("12h"))), expected);
    assert_eq!(static_prefix_breakpoint_index(&opening()), Some(2));
}

#[test]
fn no_leading_developer_message_means_no_breakpoint() {
    let mut items = opening();
    items.drain(0..3); // starts with a user message
    let plain = serde_json::to_value(request(items.clone(), None)).expect("request");
    assert_eq!(static_prefix_breakpoint_index(&items), None);
    assert_eq!(wire(&request(items, Some("12h"))), plain);

    // A developer message after the first user message is not part of the opening.
    let items = vec![
        message("user", vec![text("hi")]),
        message("developer", vec![text("later")]),
    ];
    assert_eq!(static_prefix_breakpoint_index(&items), None);
}

#[test]
fn a_websocket_continuation_carries_no_breakpoint_when_cleared() {
    let request = request(opening(), Some("12h"));
    let mut payload = ResponseCreateWsRequest::from(&request);
    payload.previous_response_id = Some("resp_1".to_string());
    payload.prompt_cache_breakpoint = None;
    let value = serde_json::to_value(&payload).expect("wire");
    assert!(!value.to_string().contains("prompt_cache_breakpoint"));
    assert_eq!(value["previous_response_id"], json!("resp_1"));
}
