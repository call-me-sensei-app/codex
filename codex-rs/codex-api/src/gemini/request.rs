//! A Codex model request as a Gemini `streamGenerateContent` body.
//!
//! Codex assembles one Responses-shaped request per model call ([`ResponsesApiRequest`]): its
//! instructions and history as `input` items, its tools, reasoning effort and output schema. This
//! module maps that request onto Google's documented `GenerateContentRequest`
//! (ai.google.dev/api/generate-content): leading system and developer messages become the
//! `systemInstruction`, the history becomes alternating `user` / `model` `contents`, tools become
//! `functionDeclarations`, and effort becomes `thinkingConfig.thinkingLevel`.
//!
//! The mapping is a pure function of the request, so the same history always yields the same
//! bytes: Gemini's implicit prompt cache only matches an identical prefix.

use super::signature;
use super::signature::Binding;
use super::tools::FREEFORM_ARGUMENT;
use super::tools::ToolTable;
use super::tools::function_declarations;
use crate::common::ResponsesApiRequest;
use crate::error::ApiError;
use codex_protocol::models::AudioReference;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::plaintext_agent_message_content;
use codex_protocol::openai_models::ReasoningEffort;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;
use std::collections::HashMap;

/// Prefix of call IDs the wire made up for calls Gemini returned without an `id`. Such IDs are
/// Codex-internal and are not sent back, so the replayed part is exactly what Gemini wrote.
pub(crate) const GENERATED_CALL_ID_PREFIX: &str = "gemini_call_";

/// A request ready to send: the body and the names its tools were declared under.
#[derive(Debug, Clone)]
pub(crate) struct GeminiRequest {
    pub(crate) body: Value,
    pub(crate) tools: ToolTable,
}

/// Builds the Gemini request for `request`.
pub(crate) fn build_request(request: &ResponsesApiRequest) -> Result<GeminiRequest, ApiError> {
    let tools = match &request.tools {
        Some(tools) => serde_json::from_str::<Vec<Value>>(tools.as_raw_value().get())
            .map_err(|err| ApiError::Stream(format!("failed to read request tools: {err}")))?,
        None => Vec::new(),
    };
    let (declarations, table) = function_declarations(&tools);

    let mut builder = ContentsBuilder::new(&table);
    for item in &request.input {
        builder.push_item(item);
    }
    let (system_parts, contents) = builder.finish()?;

    let mut body = Map::new();
    if !system_parts.is_empty() {
        body.insert(
            "systemInstruction".to_string(),
            json!({"parts": system_parts}),
        );
    }
    if !declarations.is_empty() {
        body.insert(
            "tools".to_string(),
            json!([{"functionDeclarations": declarations}]),
        );
        if let Some(mode) = function_calling_mode(&request.tool_choice) {
            body.insert(
                "toolConfig".to_string(),
                json!({"functionCallingConfig": {"mode": mode}}),
            );
        }
    }
    body.insert("contents".to_string(), Value::Array(contents));
    let generation_config = generation_config(request);
    if !generation_config.is_empty() {
        body.insert(
            "generationConfig".to_string(),
            Value::Object(generation_config),
        );
    }
    Ok(GeminiRequest {
        body: Value::Object(body),
        tools: table,
    })
}

/// The URL path of the streaming call for `model`, relative to the provider's base URL
/// (`https://generativelanguage.googleapis.com/v1beta`).
pub(crate) fn stream_path(model: &str) -> String {
    let model = model.strip_prefix("models/").unwrap_or(model);
    format!("models/{model}:streamGenerateContent")
}

fn function_calling_mode(tool_choice: &str) -> Option<&'static str> {
    match tool_choice {
        "required" => Some("ANY"),
        "none" => Some("NONE"),
        _ => None,
    }
}

fn generation_config(request: &ResponsesApiRequest) -> Map<String, Value> {
    let mut config = Map::new();
    if let Some(reasoning) = &request.reasoning {
        let mut thinking = Map::new();
        if let Some(level) = reasoning
            .effort
            .as_ref()
            .and_then(|effort| thinking_level(&request.model, effort))
        {
            thinking.insert("thinkingLevel".to_string(), json!(level));
        }
        if reasoning
            .summary
            .as_ref()
            .is_some_and(|summary| *summary != codex_protocol::config_types::ReasoningSummary::None)
        {
            thinking.insert("includeThoughts".to_string(), json!(true));
        }
        if !thinking.is_empty() {
            config.insert("thinkingConfig".to_string(), Value::Object(thinking));
        }
    }
    if let Some(format) = request.text.as_ref().and_then(|text| text.format.as_ref()) {
        config.insert("responseMimeType".to_string(), json!("application/json"));
        config.insert("responseJsonSchema".to_string(), format.schema.clone());
    }
    config
}

/// Gemini thinking levels are `low`, `medium`, `high`, and (on Gemini 4 Neon / Hydrogen)
/// `xhigh`, and thinking cannot be turned off: lower Codex efforts map to `low`, `high` maps
/// to `high`, and `xhigh` and above map to `xhigh` on models that support it (otherwise `high`).
fn thinking_level(model: &str, effort: &ReasoningEffort) -> Option<&'static str> {
    let max_level = if model_supports_xhigh(model) {
        "xhigh"
    } else {
        "high"
    };
    match effort {
        ReasoningEffort::None | ReasoningEffort::Minimal | ReasoningEffort::Low => Some("low"),
        ReasoningEffort::Medium => Some("medium"),
        ReasoningEffort::High => Some("high"),
        ReasoningEffort::XHigh
        | ReasoningEffort::Max
        | ReasoningEffort::Ultra
        | ReasoningEffort::Persistent => Some(max_level),
        ReasoningEffort::Custom(value) => match value.as_str() {
            "low" => Some("low"),
            "medium" => Some("medium"),
            "high" => Some("high"),
            "xhigh" => Some(max_level),
            _ => None,
        },
    }
}

fn model_supports_xhigh(model: &str) -> bool {
    let model = model.strip_prefix("models/").unwrap_or(model);
    let model = model.to_ascii_lowercase();
    model.starts_with("gemini-4-neon") || model.starts_with("gemini-4-hydrogen")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    User,
    Model,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Model => "model",
        }
    }
}

struct ContentsBuilder<'a> {
    tools: &'a ToolTable,
    system_parts: Vec<Value>,
    contents: Vec<(Role, Vec<Value>)>,
    /// A signature waiting for the next model part.
    pending_signature: Option<String>,
    /// Gemini names of the function calls seen so far, by Codex call ID.
    call_names: HashMap<String, String>,
    /// The first history item Gemini cannot be sent (a remote image, for example).
    error: Option<ApiError>,
}

impl<'a> ContentsBuilder<'a> {
    fn new(tools: &'a ToolTable) -> Self {
        Self {
            tools,
            system_parts: Vec::new(),
            contents: Vec::new(),
            pending_signature: None,
            call_names: HashMap::new(),
            error: None,
        }
    }

    fn push_item(&mut self, item: &ResponseItem) {
        match item {
            ResponseItem::Message { role, content, .. } => {
                let parts = self.content_parts(content);
                match role.as_str() {
                    "assistant" => {
                        for part in parts {
                            self.push_model_part(part);
                        }
                    }
                    // Codex's opening instructions (base, then the thread's developer
                    // instructions) come before any conversation: they are the stable,
                    // cacheable prefix. Developer messages later in the history stay in place.
                    "system" | "developer" if self.contents.is_empty() => {
                        self.system_parts.extend(parts);
                    }
                    _ => {
                        for part in parts {
                            self.push(Role::User, part);
                        }
                    }
                }
            }
            ResponseItem::AgentMessage {
                author, content, ..
            } => {
                if let Some(text) = plaintext_agent_message_content(content) {
                    self.push(Role::User, json!({"text": format!("[{author}]: {text}")}));
                }
            }
            ResponseItem::Reasoning {
                encrypted_content, ..
            } => {
                // Thought summaries are not sent back (Google: only signatures are required).
                let Some((binding, value)) =
                    encrypted_content.as_deref().and_then(signature::decode)
                else {
                    return;
                };
                match binding {
                    Binding::Next => self.pending_signature = Some(value.to_string()),
                    Binding::Previous => self.sign_last_model_part(value),
                }
            }
            ResponseItem::FunctionCall {
                name,
                namespace,
                arguments,
                call_id,
                ..
            } => {
                let gemini_name = self.tools.gemini_name(namespace.as_deref(), name);
                let args = match serde_json::from_str::<Value>(arguments) {
                    Ok(Value::Object(args)) => Value::Object(args),
                    // Gemini arguments are always an object; keep anything else readable.
                    Ok(other) => json!({"value": other}),
                    Err(_) => json!({"arguments": arguments}),
                };
                self.push_call(call_id, gemini_name, args);
            }
            ResponseItem::CustomToolCall {
                name,
                namespace,
                input,
                call_id,
                ..
            } => {
                let gemini_name = self.tools.gemini_name(namespace.as_deref(), name);
                self.push_call(call_id, gemini_name, json!({FREEFORM_ARGUMENT: input}));
            }
            ResponseItem::FunctionCallOutput {
                call_id,
                name,
                namespace,
                output,
                ..
            } => {
                let fallback = name
                    .as_deref()
                    .map(|name| self.tools.gemini_name(namespace.as_deref(), name));
                self.push_output(call_id.as_deref(), fallback, output);
            }
            ResponseItem::CustomToolCallOutput {
                call_id,
                name,
                output,
                ..
            } => {
                let fallback = name
                    .as_deref()
                    .map(|name| self.tools.gemini_name(None, name));
                self.push_output(Some(call_id), fallback, output);
            }
            ResponseItem::LocalShellCall { action, .. } => {
                let action = serde_json::to_string(action).unwrap_or_default();
                self.push_model_part(json!({"text": format!("[local shell call] {action}")}));
            }
            ResponseItem::ToolSearchCall { arguments, .. } => {
                self.push_model_part(json!({"text": format!("[tool search] {arguments}")}));
            }
            ResponseItem::ToolSearchOutput { tools, .. } => {
                let names: Vec<&str> = tools
                    .iter()
                    .filter_map(|tool| tool.get("name").and_then(Value::as_str))
                    .collect();
                self.push(
                    Role::User,
                    json!({"text": format!("[tool search result] {}", names.join(", "))}),
                );
            }
            ResponseItem::WebSearchCall { action, .. } => {
                let action = serde_json::to_string(action).unwrap_or_default();
                self.push_model_part(json!({"text": format!("[web search] {action}")}));
            }
            ResponseItem::ImageGenerationCall { revised_prompt, .. } => {
                let prompt = revised_prompt.as_deref().unwrap_or_default();
                self.push_model_part(json!({"text": format!("[generated an image] {prompt}")}));
            }
            // Provider-encrypted compaction, request controls and Responses Lite tool blocks have
            // no Gemini meaning; Codex's local compaction leaves a plain user summary instead.
            ResponseItem::AdditionalTools { .. }
            | ResponseItem::Compaction { .. }
            | ResponseItem::ContextCompaction { .. }
            | ResponseItem::ConfigurationUpdate { .. }
            | ResponseItem::CompactionTrigger {}
            | ResponseItem::Other => {}
        }
    }

    fn push_call(&mut self, call_id: &str, gemini_name: String, args: Value) {
        self.call_names
            .insert(call_id.to_string(), gemini_name.clone());
        let mut call = json!({"name": gemini_name, "args": args});
        if !call_id.starts_with(GENERATED_CALL_ID_PREFIX) {
            call["id"] = json!(call_id);
        }
        self.push_model_part(json!({"functionCall": call}));
    }

    fn push_output(
        &mut self,
        call_id: Option<&str>,
        fallback_name: Option<String>,
        output: &FunctionCallOutputPayload,
    ) {
        let declared = call_id.and_then(|call_id| self.call_names.get(call_id).cloned());
        let (text, media) = match output_text_and_media(&output.body) {
            Ok(result) => result,
            Err(error) => {
                self.error.get_or_insert(error);
                return;
            }
        };
        let Some(name) = declared else {
            // No function call in this request to answer (its call was rendered as text): a
            // functionResponse would be rejected, so keep the result readable instead.
            let name = fallback_name.unwrap_or_else(|| "tool".to_string());
            self.push(
                Role::User,
                json!({"text": format!("[{name} result] {text}")}),
            );
            for part in media {
                self.push(Role::User, part);
            }
            return;
        };
        let key = if output.success == Some(false) {
            "error"
        } else {
            "output"
        };
        let mut response = json!({"name": name, "response": {key: text}});
        if let Some(call_id) = call_id.filter(|id| !id.starts_with(GENERATED_CALL_ID_PREFIX)) {
            response["id"] = json!(call_id);
        }
        self.push(Role::User, json!({"functionResponse": response}));
        // A result's images follow its response in the same user content.
        for part in media {
            self.push(Role::User, part);
        }
    }

    fn push_model_part(&mut self, mut part: Value) {
        if let Some(signature) = self.pending_signature.take() {
            part["thoughtSignature"] = json!(signature);
        }
        self.push(Role::Model, part);
    }

    fn sign_last_model_part(&mut self, value: &str) {
        if let Some((Role::Model, parts)) = self.contents.last_mut()
            && let Some(part) = parts.last_mut()
            && part.get("thoughtSignature").is_none()
        {
            part["thoughtSignature"] = json!(value);
        }
    }

    fn push(&mut self, role: Role, part: Value) {
        if role == Role::User {
            // A signature never crosses a user part into a later model message.
            self.pending_signature = None;
        }
        match self.contents.last_mut() {
            Some((last_role, parts)) if *last_role == role => parts.push(part),
            _ => self.contents.push((role, vec![part])),
        }
    }

    fn content_parts(&mut self, content: &[ContentItem]) -> Vec<Value> {
        let mut parts = Vec::with_capacity(content.len());
        for item in content {
            match content_part(item) {
                Ok(part) => parts.push(part),
                Err(error) => {
                    self.error.get_or_insert(error);
                }
            }
        }
        parts
    }

    fn finish(self) -> Result<(Vec<Value>, Vec<Value>), ApiError> {
        if let Some(error) = self.error {
            return Err(error);
        }
        let contents = self
            .contents
            .into_iter()
            .map(|(role, mut parts)| {
                if role == Role::Model {
                    sign_first_call(&mut parts);
                }
                json!({"role": role.as_str(), "parts": parts})
            })
            .collect();
        Ok((self.system_parts, contents))
    }
}

/// Gemini rejects a function-calling step whose first call has no signature. A step Gemini wrote
/// keeps its own; a step another model wrote gets Google's documented skip-validation value.
fn sign_first_call(parts: &mut [Value]) {
    if let Some(first_call) = parts
        .iter_mut()
        .find(|part| part.get("functionCall").is_some())
        && first_call.get("thoughtSignature").is_none()
    {
        first_call["thoughtSignature"] = json!(signature::SKIP_VALIDATION_SIGNATURE);
    }
}

fn content_part(item: &ContentItem) -> Result<Value, ApiError> {
    match item {
        ContentItem::InputText { text } | ContentItem::OutputText { text, .. } => {
            Ok(json!({"text": text}))
        }
        ContentItem::InputImage { image, .. } => image_part(image),
        ContentItem::InputAudio { audio } => audio_part(audio),
    }
}

/// An image as Gemini `inlineData`. Gemini is not asked to fetch anything: an image that is not
/// inline data (a remote URL, an OpenAI file ID) cannot be sent and fails the request clearly.
fn image_part(image: &ImageReference) -> Result<Value, ApiError> {
    match image {
        ImageReference::Inline { image_url } => media_part(image_url, "image"),
        ImageReference::File { .. } => Err(ApiError::InvalidRequest {
            message: "The Gemini wire sends images inline only; an uploaded-file image cannot be \
sent to Gemini."
                .to_string(),
        }),
    }
}

/// Audio as Gemini `inlineData`, inline only, as images are.
fn audio_part(audio: &AudioReference) -> Result<Value, ApiError> {
    match audio {
        AudioReference::Inline { audio_url } => media_part(audio_url, "audio"),
        AudioReference::File { .. } => Err(ApiError::InvalidRequest {
            message:
                "The Gemini wire sends audio inline only; an uploaded-file audio clip cannot be \
sent to Gemini."
                    .to_string(),
        }),
    }
}

/// `data:<mime>;base64,<data>` as Gemini `inlineData`.
fn media_part(url: &str, kind: &str) -> Result<Value, ApiError> {
    url.strip_prefix("data:")
        .and_then(|rest| rest.split_once(','))
        .and_then(|(header, data)| Some((header.strip_suffix(";base64")?, data)))
        .map(|(mime_type, data)| json!({"inlineData": {"mimeType": mime_type, "data": data}}))
        .ok_or_else(|| ApiError::InvalidRequest {
            message: format!(
                "The Gemini wire sends {kind}s inline only (base64 data URLs); a remote {kind} \
URL is not fetched."
            ),
        })
}

/// A tool result as text plus its media parts.
fn output_text_and_media(body: &FunctionCallOutputBody) -> Result<(String, Vec<Value>), ApiError> {
    match body {
        FunctionCallOutputBody::Text(text) => Ok((text.clone(), Vec::new())),
        FunctionCallOutputBody::ContentItems(items) => {
            let mut texts = Vec::new();
            let mut media = Vec::new();
            for item in items {
                match item {
                    FunctionCallOutputContentItem::InputText { text } => texts.push(text.clone()),
                    FunctionCallOutputContentItem::InputImage { image, .. } => {
                        media.push(image_part(image)?);
                    }
                    FunctionCallOutputContentItem::InputAudio { audio } => {
                        media.push(audio_part(audio)?);
                    }
                    FunctionCallOutputContentItem::EncryptedContent { .. } => {}
                }
            }
            Ok((texts.join("\n"), media))
        }
    }
}

#[cfg(test)]
#[path = "request_tests.rs"]
mod tests;
