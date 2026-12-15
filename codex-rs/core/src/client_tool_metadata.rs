//! Bounds optional tool observations using the actual outgoing Responses message.
//! Only the wire copy changes; model-visible input and WebSocket continuation history stay intact.

use crate::tools::metadata_metrics;
use codex_api::MAX_RESPONSE_MESSAGE_BYTES;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::bound_executed_tool_calls_for_message;
#[cfg(test)]
use codex_utils_string::serialized_json_bytes;
use serde::Serialize;
use std::io;

pub(super) enum BoundedInputOutcome {
    Unchanged { preencoded: Option<Vec<u8>> },
    Bounded(Vec<ResponseItem>),
}

/// Captures serialized JSON bytes while `written <= limit`, then drops the buffer
/// and counts remaining bytes without allocating past the budget ceiling.
struct BoundedJsonBuffer {
    limit: usize,
    written: usize,
    buf: Option<Vec<u8>>,
}

impl BoundedJsonBuffer {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            written: 0,
            buf: Some(Vec::with_capacity(4096)),
        }
    }

    fn into_bytes(self) -> Option<Vec<u8>> {
        self.buf
    }
}

impl io::Write for BoundedJsonBuffer {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.written = self.written.saturating_add(data.len());
        if self.written <= self.limit {
            if let Some(buf) = self.buf.as_mut() {
                buf.extend_from_slice(data);
            }
        } else {
            self.buf = None;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn bounded_input_with_json<T: Serialize>(
    message: &T,
    input: &[ResponseItem],
) -> BoundedInputOutcome {
    if !input.iter().any(|item| {
        item.executed_tool_call_metadata().is_some_and(|metadata| {
            metadata.executed_tool_calls.is_some()
                || metadata.cell_id.is_some()
                || metadata.tool_calls_complete.is_some()
        })
    }) {
        return BoundedInputOutcome::Unchanged { preencoded: None };
    }
    // Serialization errors belong to the transport's existing error path, not this soft budget.
    let mut writer = BoundedJsonBuffer::new(MAX_RESPONSE_MESSAGE_BYTES);
    if serde_json::to_writer(&mut writer, message).is_err() {
        return BoundedInputOutcome::Unchanged { preencoded: None };
    }
    let message_bytes = writer.written;
    if message_bytes <= MAX_RESPONSE_MESSAGE_BYTES {
        return BoundedInputOutcome::Unchanged {
            preencoded: writer.into_bytes(),
        };
    }
    drop(writer);
    let before = metadata_metrics::metadata_bytes(input);
    let mut bounded = input.to_vec();
    let overage = message_bytes - MAX_RESPONSE_MESSAGE_BYTES;
    bound_executed_tool_calls_for_message(&mut bounded, before.saturating_sub(overage));
    let after = metadata_metrics::metadata_bytes(&bounded);
    if before == after {
        return BoundedInputOutcome::Unchanged { preencoded: None };
    }
    metadata_metrics::record_shedding("message", before, after, codex_otel::global().as_ref());
    // Ordinary content alone can exceed the soft limit. Preserve it and existing error handling.
    BoundedInputOutcome::Bounded(bounded)
}

#[cfg(test)]
pub(super) fn bounded_input<T: Serialize>(
    message: &T,
    input: &[ResponseItem],
) -> Option<Vec<ResponseItem>> {
    match bounded_input_with_json(message, input) {
        BoundedInputOutcome::Unchanged { .. } => None,
        BoundedInputOutcome::Bounded(bounded) => Some(bounded),
    }
}

#[cfg(test)]
#[path = "client_tool_metadata_tests.rs"]
mod tests;
