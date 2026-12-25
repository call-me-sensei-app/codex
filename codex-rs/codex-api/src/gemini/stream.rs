//! Gemini `streamGenerateContent?alt=sse` chunks as Codex response events.
//!
//! Each SSE `data:` line is one `GenerateContentResponse`: a candidate whose `content.parts` are
//! the next slice of the reply, plus, on later chunks, `finishReason` and `usageMetadata`. The
//! stream simply ends after the last chunk; there is no terminal event.
//!
//! Parts arrive in order: thought summaries (`thought: true`), reply text, function calls. They
//! become the item sequence Codex expects from the Responses stream: a reasoning item streamed as
//! summary deltas, an assistant message streamed as text deltas, and one completed item per call,
//! then `Completed` with the response's usage. Thought signatures are kept in reasoning items
//! next to the parts they sign (see [`super::signature`]).

use super::error::stream_error;
use super::request::GENERATED_CALL_ID_PREFIX;
use super::signature;
use super::signature::Binding;
use super::tools::FREEFORM_ARGUMENT;
use super::tools::ToolKind;
use super::tools::ToolTable;
use crate::common::ResponseEvent;
use crate::error::ApiError;
use crate::sse::FastEventStream;
use crate::telemetry::SseTelemetry;
use codex_client::ByteStream;
use codex_protocol::error::ResponseIncompleteError;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ReasoningItemReasoningSummary;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TokenUsage;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::Value;
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio::time::timeout;
use tracing::debug;
use tracing::trace;

/// Reasoning item being streamed.
#[derive(Debug, Default)]
struct OpenReasoning {
    text: String,
    /// A signature that arrived on a thought part, owned by the part after this item.
    signature: Option<String>,
}

/// Assistant message being streamed.
#[derive(Debug, Default)]
struct OpenMessage {
    text: String,
    /// A signature on one of the message's text parts, owned by the message itself.
    signature: Option<String>,
}

/// Turns the chunks of one Gemini response into Codex events.
#[derive(Debug)]
pub(crate) struct GeminiStreamState {
    tools: ToolTable,
    response_id: Option<String>,
    created_sent: bool,
    reasoning: Option<OpenReasoning>,
    message: Option<OpenMessage>,
    finish_reason: Option<String>,
    finish_message: Option<String>,
    usage: Option<TokenUsage>,
    generated_calls: usize,
}

impl GeminiStreamState {
    pub(crate) fn new(tools: ToolTable) -> Self {
        Self {
            tools,
            response_id: None,
            created_sent: false,
            reasoning: None,
            message: None,
            finish_reason: None,
            finish_message: None,
            usage: None,
            generated_calls: 0,
        }
    }

    /// Events for one parsed chunk.
    #[cfg(test)]
    pub(crate) fn on_chunk(&mut self, chunk: &Value) -> Result<Vec<ResponseEvent>, ApiError> {
        if let Some(error) = chunk.get("error") {
            return Err(stream_error(error));
        }
        let mut events = Vec::new();
        if let Some(response_id) = chunk.get("responseId").and_then(Value::as_str) {
            self.response_id
                .get_or_insert_with(|| response_id.to_string());
        }
        if !self.created_sent {
            self.created_sent = true;
            events.push(ResponseEvent::Created {
                response_id: self.response_id.clone(),
            });
        }
        if let Some(reason) = chunk
            .get("promptFeedback")
            .and_then(|feedback| feedback.get("blockReason"))
            .and_then(Value::as_str)
        {
            return Err(ApiError::InvalidPrompt {
                message: format!("Gemini blocked the prompt ({reason})"),
            });
        }
        if let Some(usage) = chunk.get("usageMetadata") {
            self.usage = Some(token_usage(usage));
        }
        let Some(candidate) = chunk
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|candidates| candidates.first())
        else {
            return Ok(events);
        };
        for part in candidate
            .get("content")
            .and_then(|content| content.get("parts"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            self.on_part(part, &mut events);
        }
        if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.to_string());
        }
        if let Some(message) = candidate.get("finishMessage").and_then(Value::as_str) {
            self.finish_message = Some(message.to_string());
        }
        Ok(events)
    }

    #[cfg(test)]
    fn on_part(&mut self, part: &Value, events: &mut Vec<ResponseEvent>) {
        let signature = part
            .get("thoughtSignature")
            .and_then(Value::as_str)
            .filter(|signature| !signature.is_empty())
            .map(str::to_string);
        if let Some(call) = part.get("functionCall") {
            self.close_message(events);
            let mut signature = signature;
            // The usual shape: thoughts, then the step's first call carrying the signature.
            if let Some(reasoning) = self.reasoning.as_mut()
                && reasoning.signature.is_none()
                && signature.is_some()
            {
                reasoning.signature = signature.take();
            }
            self.close_reasoning(events);
            if let Some(signature) = signature {
                events.push(signature_item(&signature, Binding::Next));
            }
            events.push(ResponseEvent::OutputItemDone(self.call_item(call)));
            return;
        }
        let Some(text) = part.get("text").and_then(Value::as_str) else {
            debug!("Gemini wire skips a part it does not map: {part}");
            if let Some(signature) = signature {
                self.close_open_items(events);
                events.push(signature_item(&signature, Binding::Previous));
            }
            return;
        };
        if part.get("thought").and_then(Value::as_bool) == Some(true) {
            self.close_message(events);
            let reasoning = match self.reasoning.as_mut() {
                Some(reasoning) => reasoning,
                None => {
                    events.push(ResponseEvent::OutputItemAdded(reasoning_item(
                        String::new(),
                        None,
                    )));
                    self.reasoning.insert(OpenReasoning::default())
                }
            };
            if !text.is_empty() {
                reasoning.text.push_str(text);
                events.push(ResponseEvent::ReasoningSummaryDelta {
                    delta: text.to_string(),
                    summary_index: 0,
                });
            }
            if let Some(signature) = signature {
                reasoning.signature = Some(signature);
            }
            return;
        }
        if text.is_empty() && self.message.is_none() {
            // A signature-only part after the reply's other parts (Gemini streams the last
            // part's signature on its own): it belongs to the part before it.
            if let Some(signature) = signature {
                self.close_open_items(events);
                events.push(signature_item(&signature, Binding::Previous));
            }
            return;
        }
        self.close_reasoning(events);
        let message = match self.message.as_mut() {
            Some(message) => message,
            None => {
                events.push(ResponseEvent::OutputItemAdded(message_item(String::new())));
                self.message.insert(OpenMessage::default())
            }
        };
        if !text.is_empty() {
            message.text.push_str(text);
            events.push(ResponseEvent::OutputTextDelta(text.to_string()));
        }
        if let Some(signature) = signature {
            message.signature = Some(signature);
        }
    }

    fn call_item(&mut self, call: &Value) -> ResponseItem {
        let gemini_name = call.get("name").and_then(Value::as_str).unwrap_or_default();
        let call_id = call
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                self.generated_calls += 1;
                format!(
                    "{GENERATED_CALL_ID_PREFIX}{}_{}",
                    self.response_id.as_deref().unwrap_or("response"),
                    self.generated_calls
                )
            });
        let args = call
            .get("args")
            .cloned()
            .unwrap_or_else(|| Value::Object(Default::default()));
        let target = self.tools.target(gemini_name);
        match target.kind {
            ToolKind::Function => ResponseItem::FunctionCall {
                encrypted_content: None,
                status: None,
                id: None,
                name: target.name,
                namespace: target.namespace,
                arguments: args.to_string(),
                encrypted_function_args: None,
                call_id,
                internal_chat_message_metadata_passthrough: None,
            },
            ToolKind::Freeform => ResponseItem::CustomToolCall {
                encrypted_content: None,
                id: None,
                status: None,
                call_id,
                name: target.name,
                namespace: target.namespace,
                input: match args.get(FREEFORM_ARGUMENT) {
                    Some(Value::String(input)) => input.clone(),
                    Some(other) => other.to_string(),
                    None => args.to_string(),
                },
                internal_chat_message_metadata_passthrough: None,
            },
        }
    }

    fn close_open_items(&mut self, events: &mut Vec<ResponseEvent>) {
        self.close_reasoning(events);
        self.close_message(events);
    }

    fn close_reasoning(&mut self, events: &mut Vec<ResponseEvent>) {
        if let Some(reasoning) = self.reasoning.take() {
            let encrypted = reasoning
                .signature
                .map(|signature| signature::encode(&signature, Binding::Next));
            events.push(ResponseEvent::OutputItemDone(reasoning_item(
                reasoning.text,
                encrypted,
            )));
        }
    }

    fn close_message(&mut self, events: &mut Vec<ResponseEvent>) {
        if let Some(message) = self.message.take() {
            events.push(ResponseEvent::OutputItemDone(message_item(message.text)));
            if let Some(signature) = message.signature {
                events.push(signature_item(&signature, Binding::Previous));
            }
        }
    }

    /// Events once the stream has ended: the open items, then `Completed`, or the error that
    /// ended the response early.
    pub(crate) fn finish(mut self) -> Result<Vec<ResponseEvent>, ApiError> {
        let mut events = Vec::new();
        self.close_open_items(&mut events);
        let response_id = self
            .response_id
            .clone()
            .unwrap_or_else(|| "gemini-response".to_string());
        match self.finish_reason.as_deref() {
            None if self.usage.is_none() => {
                return Err(ApiError::Stream(
                    "stream closed before Gemini finished the response".to_string(),
                ));
            }
            // Some deployments end a stream with usage but no reason; treat it as a normal end.
            None | Some("STOP") | Some("FINISH_REASON_UNSPECIFIED") => {}
            Some("MAX_TOKENS") => {
                return Err(ApiError::ResponseIncomplete(Box::new(
                    ResponseIncompleteError {
                        partial_output: Vec::new(),
                        reason: "max_output_tokens".to_string(),
                        response_id: Some(response_id),
                        token_usage: self.usage,
                    },
                )));
            }
            Some(
                "SAFETY"
                | "RECITATION"
                | "BLOCKLIST"
                | "PROHIBITED_CONTENT"
                | "SPII"
                | "IMAGE_SAFETY"
                | "IMAGE_PROHIBITED_CONTENT"
                | "IMAGE_RECITATION",
            ) => return Err(ApiError::ContentFilter),
            Some(reason) => {
                let detail = self
                    .finish_message
                    .as_deref()
                    .map(|message| format!(": {message}"))
                    .unwrap_or_default();
                return Err(ApiError::Stream(format!(
                    "Gemini ended the response early ({reason}){detail}"
                )));
            }
        }
        events.push(ResponseEvent::Completed {
            interrupted: false,
            response_id,
            engine_timing: None,
            token_usage: self.usage,
            usage_metadata: None,
            reasoning_removals: None,
            end_turn: None,
        });
        Ok(events)
    }
}

/// Codex token usage from Gemini `usageMetadata`. Gemini's prompt count includes the cached
/// tokens, as Codex's input count does; its thinking tokens are billed as output and are counted
/// in Codex's output and reasoning counts.
#[cfg(test)]
pub(crate) fn token_usage(usage: &Value) -> TokenUsage {
    let count = |key: &str| usage.get(key).and_then(Value::as_i64).unwrap_or(0);
    let input_tokens = count("promptTokenCount") + count("toolUsePromptTokenCount");
    let reasoning_output_tokens = count("thoughtsTokenCount");
    let output_tokens = count("candidatesTokenCount") + reasoning_output_tokens;
    let total_tokens = match count("totalTokenCount") {
        0 => input_tokens + output_tokens,
        total => total,
    };
    TokenUsage {
        input_tokens,
        cached_input_tokens: count("cachedContentTokenCount"),
        cache_write_input_tokens: 0,
        output_tokens,
        reasoning_output_tokens,
        total_tokens,
        codex_rollout_budget_units: None,
    }
}

fn reasoning_item(text: String, encrypted_content: Option<String>) -> ResponseItem {
    ResponseItem::Reasoning {
        id: None,
        summary: if text.is_empty() {
            Vec::new()
        } else {
            vec![ReasoningItemReasoningSummary::SummaryText { text }]
        },
        content: None,
        encrypted_content,
        internal_chat_message_metadata_passthrough: None,
    }
}

fn signature_item(signature: &str, binding: Binding) -> ResponseEvent {
    ResponseEvent::OutputItemDone(reasoning_item(
        String::new(),
        Some(signature::encode(signature, binding)),
    ))
}

fn message_item(text: String) -> ResponseItem {
    ResponseItem::Message {
        encrypted_content: None,
        status: None,
        id: None,
        role: "assistant".to_string(),
        content: if text.is_empty() {
            Vec::new()
        } else {
            vec![ContentItem::OutputText {
                text,
                annotations: None,
                logprobs: None,
            }]
        },
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

/// Typed Gemini SSE chunk for allocation-light streaming without building an intermediate
/// `serde_json::Value` tree on every text/thought delta.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiChunkWire<'a> {
    error: Option<Value>,
    #[serde(borrow)]
    response_id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    prompt_feedback: Option<GeminiPromptFeedbackWire<'a>>,
    usage_metadata: Option<GeminiUsageMetadataWire>,
    #[serde(borrow)]
    candidates: Option<Vec<GeminiCandidateWire<'a>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiPromptFeedbackWire<'a> {
    #[serde(borrow)]
    block_reason: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiUsageMetadataWire {
    prompt_token_count: Option<i64>,
    tool_use_prompt_token_count: Option<i64>,
    thoughts_token_count: Option<i64>,
    candidates_token_count: Option<i64>,
    total_token_count: Option<i64>,
    cached_content_token_count: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiCandidateWire<'a> {
    #[serde(borrow)]
    content: Option<GeminiContentWire<'a>>,
    #[serde(borrow)]
    finish_reason: Option<Cow<'a, str>>,
    #[serde(borrow)]
    finish_message: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct GeminiContentWire<'a> {
    #[serde(borrow)]
    parts: Option<Vec<GeminiPartWire<'a>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiPartWire<'a> {
    #[serde(borrow)]
    text: Option<Cow<'a, str>>,
    thought: Option<bool>,
    #[serde(borrow)]
    thought_signature: Option<Cow<'a, str>>,
    function_call: Option<Value>,
}

impl GeminiStreamState {
    pub(crate) fn on_chunk_str(
        &mut self,
        json: &str,
    ) -> Result<Result<Vec<ResponseEvent>, ApiError>, serde_json::Error> {
        let chunk: GeminiChunkWire<'_> = serde_json::from_str(json)?;
        Ok(self.on_chunk_wire(chunk))
    }

    fn on_chunk_wire(&mut self, chunk: GeminiChunkWire<'_>) -> Result<Vec<ResponseEvent>, ApiError> {
        if let Some(error) = chunk.error.as_ref() {
            return Err(stream_error(error));
        }
        let mut events = Vec::new();
        if let Some(response_id) = chunk.response_id {
            self.response_id
                .get_or_insert_with(|| response_id.into_owned());
        }
        if !self.created_sent {
            self.created_sent = true;
            events.push(ResponseEvent::Created {
                response_id: self.response_id.clone(),
            });
        }
        if let Some(reason) = chunk
            .prompt_feedback
            .and_then(|feedback| feedback.block_reason)
        {
            return Err(ApiError::InvalidPrompt {
                message: format!("Gemini blocked the prompt ({reason})"),
            });
        }
        if let Some(usage) = chunk.usage_metadata {
            let input_tokens = usage.prompt_token_count.unwrap_or(0)
                + usage.tool_use_prompt_token_count.unwrap_or(0);
            let reasoning_output_tokens = usage.thoughts_token_count.unwrap_or(0);
            let output_tokens =
                usage.candidates_token_count.unwrap_or(0) + reasoning_output_tokens;
            let total_tokens = match usage.total_token_count.unwrap_or(0) {
                0 => input_tokens + output_tokens,
                total => total,
            };
            self.usage = Some(TokenUsage {
                input_tokens,
                cached_input_tokens: usage.cached_content_token_count.unwrap_or(0),
                cache_write_input_tokens: 0,
                output_tokens,
                reasoning_output_tokens,
                total_tokens,
                codex_rollout_budget_units: None,
            });
        }
        let Some(candidate) = chunk.candidates.and_then(|mut c| c.drain(..).next()) else {
            return Ok(events);
        };
        if let Some(parts) = candidate.content.and_then(|content| content.parts) {
            for part in parts {
                self.on_part_wire(part, &mut events);
            }
        }
        if let Some(reason) = candidate.finish_reason {
            self.finish_reason = Some(reason.into_owned());
        }
        if let Some(message) = candidate.finish_message {
            self.finish_message = Some(message.into_owned());
        }
        Ok(events)
    }

    fn on_part_wire(&mut self, part: GeminiPartWire<'_>, events: &mut Vec<ResponseEvent>) {
        let signature = part
            .thought_signature
            .filter(|sig| !sig.is_empty())
            .map(Cow::into_owned);
        if let Some(call) = part.function_call.as_ref() {
            self.close_message(events);
            let mut signature = signature;
            if let Some(reasoning) = self.reasoning.as_mut()
                && reasoning.signature.is_none()
                && signature.is_some()
            {
                reasoning.signature = signature.take();
            }
            self.close_reasoning(events);
            if let Some(signature) = signature {
                events.push(signature_item(&signature, Binding::Next));
            }
            events.push(ResponseEvent::OutputItemDone(self.call_item(call)));
            return;
        }
        let Some(text) = part.text else {
            debug!("Gemini wire skips a part it does not map");
            if let Some(signature) = signature {
                self.close_open_items(events);
                events.push(signature_item(&signature, Binding::Previous));
            }
            return;
        };
        if part.thought == Some(true) {
            self.close_message(events);
            let reasoning = match self.reasoning.as_mut() {
                Some(reasoning) => reasoning,
                None => {
                    events.push(ResponseEvent::OutputItemAdded(reasoning_item(
                        String::new(),
                        None,
                    )));
                    self.reasoning.insert(OpenReasoning::default())
                }
            };
            if !text.is_empty() {
                reasoning.text.push_str(&text);
                events.push(ResponseEvent::ReasoningSummaryDelta {
                    delta: text.into_owned(),
                    summary_index: 0,
                });
            }
            if let Some(signature) = signature {
                reasoning.signature = Some(signature);
            }
            return;
        }
        if text.is_empty() && self.message.is_none() {
            if let Some(signature) = signature {
                self.close_open_items(events);
                events.push(signature_item(&signature, Binding::Previous));
            }
            return;
        }
        self.close_reasoning(events);
        let message = match self.message.as_mut() {
            Some(message) => message,
            None => {
                events.push(ResponseEvent::OutputItemAdded(message_item(String::new())));
                self.message.insert(OpenMessage::default())
            }
        };
        if !text.is_empty() {
            message.text.push_str(&text);
            events.push(ResponseEvent::OutputTextDelta(text.into_owned()));
        }
        if let Some(signature) = signature {
            message.signature = Some(signature);
        }
    }
}

/// Reads the SSE body, sending events to `tx_event` until the response ends, fails, goes idle
/// for `idle_timeout`, or the consumer goes away.
pub(crate) async fn process_sse(
    stream: ByteStream,
    mut state: GeminiStreamState,
    tx_event: mpsc::Sender<Result<ResponseEvent, ApiError>>,
    idle_timeout: Duration,
    telemetry: Option<Arc<dyn SseTelemetry>>,
) {
    let mut stream = FastEventStream::new(stream);
    loop {
        let start = Instant::now();
        let response = tokio::select! {
            biased;
            _ = tx_event.closed() => return,
            response = timeout(idle_timeout, stream.next()) => response,
        };
        if let Some(telemetry) = telemetry.as_ref() {
            telemetry.on_sse_poll(&response, start.elapsed());
        }
        let sse = match response {
            Ok(Some(Ok(sse))) => sse,
            Ok(Some(Err(err))) => {
                let error = match err {
                    eventsource_stream::EventStreamError::Transport(
                        error @ codex_client::TransportError::Policy(_),
                    ) => ApiError::Transport(error),
                    error => ApiError::Stream(error.to_string()),
                };
                let _ = tx_event.send(Err(error)).await;
                return;
            }
            Ok(None) => {
                match state.finish() {
                    Ok(events) => {
                        for event in events {
                            if tx_event.send(Ok(event)).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(error) => {
                        let _ = tx_event.send(Err(error)).await;
                    }
                }
                return;
            }
            Err(_) => {
                let _ = tx_event
                    .send(Err(ApiError::Stream(format!(
                        "idle timeout waiting for Gemini ({} s without data)",
                        idle_timeout.as_secs()
                    ))))
                    .await;
                return;
            }
        };
        trace!("Gemini SSE event: {}", &sse.data);
        if sse.data.trim().is_empty() {
            continue;
        }
        let chunk_res = match state.on_chunk_str(&sse.data) {
            Ok(res) => res,
            Err(err) => {
                debug!(
                    error_line = err.line(),
                    payload_bytes = sse.data.len(),
                    "Failed to parse Gemini SSE chunk"
                );
                continue;
            }
        };
        match chunk_res {
            Ok(events) => {
                for event in events {
                    if tx_event.send(Ok(event)).await.is_err() {
                        return;
                    }
                }
            }
            Err(error) => {
                let _ = tx_event.send(Err(error)).await;
                return;
            }
        }
    }
}

#[cfg(test)]
#[path = "stream_tests.rs"]
mod tests;
