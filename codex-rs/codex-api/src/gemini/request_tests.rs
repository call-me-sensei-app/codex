use super::*;
use crate::common::Reasoning;
use crate::common::ResponsesApiTools;
use crate::common::TextControls;
use crate::common::TextFormat;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::ReasoningItemReasoningSummary;
use pretty_assertions::assert_eq;
use serde_json::value::RawValue;
use std::sync::Arc;

fn request(input: Vec<ResponseItem>, tools: Value) -> ResponsesApiRequest {
    let raw: Box<RawValue> = serde_json::value::to_raw_value(&tools).expect("tools encode");
    ResponsesApiRequest {
        model: "gemini-4-carbon".to_string(),
        stream: true,
        service_tier: None,
        input,
        tools: Some(ResponsesApiTools::from(Arc::<RawValue>::from(raw))),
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

fn text(role: &str, value: &str) -> ResponseItem {
    let item = if role == "assistant" {
        ContentItem::OutputText {
            text: value.to_string(),
            annotations: None,
            logprobs: None,
        }
    } else {
        ContentItem::InputText {
            text: value.to_string(),
        }
    };
    message(role, vec![item])
}

fn reasoning(summary: &str, encrypted_content: Option<String>) -> ResponseItem {
    ResponseItem::Reasoning {
        id: None,
        summary: vec![ReasoningItemReasoningSummary::SummaryText {
            text: summary.to_string(),
        }],
        content: None,
        encrypted_content,
        internal_chat_message_metadata_passthrough: None,
    }
}

fn function_call(
    name: &str,
    namespace: Option<&str>,
    arguments: &str,
    call_id: &str,
) -> ResponseItem {
    ResponseItem::FunctionCall {
        encrypted_content: None,
        status: None,
        id: None,
        name: name.to_string(),
        namespace: namespace.map(str::to_string),
        arguments: arguments.to_string(),
        encrypted_function_args: None,
        call_id: call_id.to_string(),
        internal_chat_message_metadata_passthrough: None,
    }
}

fn function_output(
    call_id: &str,
    body: FunctionCallOutputBody,
    success: Option<bool>,
) -> ResponseItem {
    ResponseItem::FunctionCallOutput {
        id: None,
        call_id: Some(call_id.to_string()),
        name: None,
        namespace: None,
        output: FunctionCallOutputPayload { body, success },
        internal_chat_message_metadata_passthrough: None,
    }
}

fn tools() -> Value {
    json!([
        {"type": "function", "name": "get_scene", "description": "Reads the scene.", "strict": false,
         "parameters": {"type": "object", "properties": {}}},
        {"type": "custom", "name": "exec", "description": "Runs code.",
         "format": {"type": "text", "syntax": "", "definition": ""}},
        {"type": "namespace", "name": "mcp__blender__", "description": "",
         "tools": [{"type": "function", "name": "render", "description": "Renders.", "strict": false,
                    "parameters": {"type": "object", "properties": {}}}]}
    ])
}

#[test]
fn maps_a_tool_calling_history_with_signatures() {
    let png = "data:image/png;base64,iVBORw0KGgo=";
    let input = vec![
        text("developer", "You are Angelo."),
        text("developer", "Tools are Blender's."),
        message(
            "user",
            vec![
                ContentItem::InputText {
                    text: "Make a cube".to_string(),
                },
                ContentItem::InputImage {
                    image: ImageReference::Inline {
                        image_url: png.into(),
                    },
                    detail: None,
                },
            ],
        ),
        reasoning(
            "Planning",
            Some(signature::encode("SIG_CALL", Binding::Next)),
        ),
        function_call("get_scene", None, r#"{"depth":2}"#, "call-1"),
        function_call("render", Some("mcp__blender__"), "{}", "call-2"),
        function_output(
            "call-1",
            FunctionCallOutputBody::Text("1 object".into()),
            Some(true),
        ),
        function_output(
            "call-2",
            FunctionCallOutputBody::ContentItems(vec![
                FunctionCallOutputContentItem::InputText {
                    text: "rendered".to_string(),
                },
                FunctionCallOutputContentItem::InputImage {
                    image: ImageReference::Inline {
                        image_url: png.into(),
                    },
                    detail: None,
                },
            ]),
            None,
        ),
        ResponseItem::CustomToolCall {
            encrypted_content: None,
            id: None,
            status: None,
            call_id: "call-3".to_string(),
            name: "exec".to_string(),
            namespace: None,
            input: "bpy.ops.mesh.primitive_cube_add()".to_string(),
            internal_chat_message_metadata_passthrough: None,
        },
        ResponseItem::CustomToolCallOutput {
            id: None,
            call_id: "call-3".to_string(),
            name: None,
            output: FunctionCallOutputPayload {
                body: FunctionCallOutputBody::Text("Traceback: boom".into()),
                success: Some(false),
            },
            internal_chat_message_metadata_passthrough: None,
        },
        text("assistant", "Done."),
        reasoning("", Some(signature::encode("SIG_TEXT", Binding::Previous))),
        text("developer", "A later note."),
        text("user", "Thanks"),
    ];

    let gemini = build_request(&request(input, tools())).expect("request builds");

    assert_eq!(
        gemini.body,
        json!({
            "systemInstruction": {"parts": [{"text": "You are Angelo."}, {"text": "Tools are Blender's."}]},
            "tools": [{"functionDeclarations": [
                {"name": "get_scene", "description": "Reads the scene.",
                 "parametersJsonSchema": {"type": "object", "properties": {}}},
                {"name": "exec", "description": "Runs code.",
                 "parametersJsonSchema": {"type": "object", "required": ["input"], "properties": {
                     "input": {"type": "string", "description": "The tool's raw input, sent verbatim."}}}},
                {"name": "mcp__blender__render", "description": "Renders.",
                 "parametersJsonSchema": {"type": "object", "properties": {}}}
            ]}],
            "contents": [
                {"role": "user", "parts": [
                    {"text": "Make a cube"},
                    {"inlineData": {"mimeType": "image/png", "data": "iVBORw0KGgo="}}]},
                {"role": "model", "parts": [
                    {"functionCall": {"id": "call-1", "name": "get_scene", "args": {"depth": 2}},
                     "thoughtSignature": "SIG_CALL"},
                    {"functionCall": {"id": "call-2", "name": "mcp__blender__render", "args": {}}}]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "call-1", "name": "get_scene", "response": {"output": "1 object"}}},
                    {"functionResponse": {"id": "call-2", "name": "mcp__blender__render",
                                          "response": {"output": "rendered"}}},
                    {"inlineData": {"mimeType": "image/png", "data": "iVBORw0KGgo="}}]},
                {"role": "model", "parts": [
                    {"functionCall": {"id": "call-3", "name": "exec",
                                      "args": {"input": "bpy.ops.mesh.primitive_cube_add()"}},
                     "thoughtSignature": "skip_thought_signature_validator"}]},
                {"role": "user", "parts": [
                    {"functionResponse": {"id": "call-3", "name": "exec", "response": {"error": "Traceback: boom"}}}]},
                {"role": "model", "parts": [{"text": "Done.", "thoughtSignature": "SIG_TEXT"}]},
                {"role": "user", "parts": [{"text": "A later note."}, {"text": "Thanks"}]}
            ]
        })
    );
}

#[test]
fn maps_effort_thought_summaries_and_output_schema() {
    let mut request = request(vec![text("user", "hi")], json!([]));
    request.reasoning = Some(Reasoning {
        effort: Some(ReasoningEffort::Medium),
        summary: Some(ReasoningSummary::Auto),
        context: None,
    });
    request.text = Some(TextControls {
        verbosity: None,
        format: Some(TextFormat {
            r#type: Default::default(),
            strict: true,
            schema: json!({"type": "object"}),
            name: "codex_output_schema".to_string(),
        }),
    });
    request.tool_choice = "required".to_string();

    let body = build_request(&request).expect("request builds").body;

    assert_eq!(body.get("tools"), None, "no tools, no declarations");
    assert_eq!(body.get("toolConfig"), None);
    assert_eq!(
        body["generationConfig"],
        json!({
            "thinkingConfig": {"thinkingLevel": "medium", "includeThoughts": true},
            "responseMimeType": "application/json",
            "responseJsonSchema": {"type": "object"}
        })
    );
}

#[test]
fn thinking_levels_cover_every_codex_effort() {
    let carbon_cases = [
        (ReasoningEffort::None, Some("low")),
        (ReasoningEffort::Minimal, Some("low")),
        (ReasoningEffort::Low, Some("low")),
        (ReasoningEffort::Medium, Some("medium")),
        (ReasoningEffort::High, Some("high")),
        (ReasoningEffort::XHigh, Some("high")),
        (ReasoningEffort::Max, Some("high")),
        (ReasoningEffort::Custom("high".to_string()), Some("high")),
        (ReasoningEffort::Custom("xhigh".to_string()), Some("high")),
        (ReasoningEffort::Custom("turbo".to_string()), None),
    ];
    for (effort, level) in carbon_cases {
        assert_eq!(
            thinking_level("gemini-4-carbon", &effort),
            level,
            "carbon {effort:?}"
        );
    }

    let neon_cases = [
        (ReasoningEffort::Low, Some("low")),
        (ReasoningEffort::Medium, Some("medium")),
        (ReasoningEffort::High, Some("high")),
        (ReasoningEffort::XHigh, Some("xhigh")),
        (ReasoningEffort::Max, Some("xhigh")),
        (ReasoningEffort::Custom("xhigh".to_string()), Some("xhigh")),
    ];
    for model in ["gemini-4-neon", "models/gemini-4-hydrogen"] {
        for (effort, level) in &neon_cases {
            assert_eq!(thinking_level(model, effort), *level, "{model} {effort:?}");
        }
    }

    let mut neon_request = request(vec![text("user", "hi")], json!([]));
    neon_request.model = "gemini-4-neon".to_string();
    neon_request.reasoning = Some(Reasoning {
        effort: Some(ReasoningEffort::XHigh),
        summary: None,
        context: None,
    });
    let body = build_request(&neon_request).expect("request builds").body;
    assert_eq!(
        body["generationConfig"],
        json!({"thinkingConfig": {"thinkingLevel": "xhigh"}})
    );
}

#[test]
fn tool_choice_maps_to_function_calling_mode() {
    let mut request = request(vec![text("user", "hi")], tools());
    request.tool_choice = "required".to_string();
    let body = build_request(&request).expect("request builds").body;
    assert_eq!(
        body["toolConfig"],
        json!({"functionCallingConfig": {"mode": "ANY"}})
    );
    request.tool_choice = "auto".to_string();
    let body = build_request(&request).expect("request builds").body;
    assert_eq!(body.get("toolConfig"), None);
}

#[test]
fn generated_call_ids_stay_local_and_orphan_outputs_become_text() {
    let generated = format!("{GENERATED_CALL_ID_PREFIX}r1_1");
    let input = vec![
        text("user", "go"),
        reasoning("", Some(signature::encode("SIG", Binding::Next))),
        function_call("get_scene", None, "not json", &generated),
        function_output(&generated, FunctionCallOutputBody::Text("ok".into()), None),
        function_output(
            "from-elsewhere",
            FunctionCallOutputBody::Text("late".into()),
            None,
        ),
    ];
    let body = build_request(&request(input, tools()))
        .expect("request builds")
        .body;
    assert_eq!(
        body["contents"],
        json!([
            {"role": "user", "parts": [{"text": "go"}]},
            {"role": "model", "parts": [
                {"functionCall": {"name": "get_scene", "args": {"arguments": "not json"}},
                 "thoughtSignature": "SIG"}]},
            {"role": "user", "parts": [
                {"functionResponse": {"name": "get_scene", "response": {"output": "ok"}}},
                {"text": "[tool result] late"}]}
        ])
    );
}

#[test]
fn a_signature_never_crosses_a_user_turn() {
    let input = vec![
        text("user", "one"),
        reasoning("", Some(signature::encode("STALE", Binding::Next))),
        text("user", "two"),
        text("assistant", "answer"),
    ];
    let body = build_request(&request(input, json!([])))
        .expect("request builds")
        .body;
    assert_eq!(
        body["contents"],
        json!([
            {"role": "user", "parts": [{"text": "one"}, {"text": "two"}]},
            {"role": "model", "parts": [{"text": "answer"}]}
        ])
    );
}

#[test]
fn the_same_history_always_yields_the_same_bytes() {
    let input = vec![
        text("developer", "base"),
        text("user", "hi"),
        function_call("get_scene", None, r#"{"b":1,"a":2}"#, "c1"),
        function_output("c1", FunctionCallOutputBody::Text("x".into()), None),
    ];
    let first = serde_json::to_vec(
        &build_request(&request(input.clone(), tools()))
            .expect("builds")
            .body,
    )
    .expect("encodes");
    let second = serde_json::to_vec(
        &build_request(&request(input, tools()))
            .expect("builds")
            .body,
    )
    .expect("encodes");
    assert_eq!(first, second);
}

#[test]
fn stream_path_names_the_model_once() {
    assert_eq!(
        stream_path("gemini-4-carbon"),
        "models/gemini-4-carbon:streamGenerateContent"
    );
    assert_eq!(
        stream_path("models/gemini-4-carbon"),
        "models/gemini-4-carbon:streamGenerateContent"
    );
}

#[test]
fn images_that_are_not_inline_fail_clearly() {
    for image in [
        ImageReference::Inline {
            image_url: "https://example.com/cat.png".into(),
        },
        ImageReference::File {
            file_id: "file-123".to_string(),
        },
    ] {
        let input = vec![message(
            "user",
            vec![ContentItem::InputImage {
                image,
                detail: None,
            }],
        )];
        let error = build_request(&request(input, json!([]))).expect_err("not sendable");
        assert!(
            matches!(&error, ApiError::InvalidRequest { message } if message.contains("inline")),
            "{error:?}"
        );
    }
}

#[test]
fn angelo_shaped_tool_names_are_sent_and_read_back_unchanged() {
    let names = [
        "angelo_scene_program",
        "angelo_delegate",
        "get_scene_info",
        "exec",
        "wait",
    ];
    let tools: Vec<Value> = names
        .iter()
        .map(|name| {
            json!({"type": "function", "name": name, "description": "", "strict": false,
                   "parameters": {"type": "object", "properties": {}}})
        })
        .collect();
    let input = vec![
        text("user", "go"),
        function_call("angelo_scene_program", None, "{}", "c1"),
        function_output("c1", FunctionCallOutputBody::Text("ok".into()), None),
    ];
    let gemini = build_request(&request(input, Value::Array(tools))).expect("request builds");
    let declared: Vec<&str> = gemini.body["tools"][0]["functionDeclarations"]
        .as_array()
        .expect("declarations")
        .iter()
        .filter_map(|declaration| declaration["name"].as_str())
        .collect();
    assert_eq!(declared, names);
    assert_eq!(
        gemini.body["contents"][1]["parts"][0]["functionCall"]["name"],
        "angelo_scene_program"
    );
    assert_eq!(
        gemini.body["contents"][2]["parts"][0]["functionResponse"]["name"],
        "angelo_scene_program"
    );
    for name in names {
        let target = gemini.tools.target(name);
        assert_eq!((target.name.as_str(), target.namespace), (name, None));
    }
}
