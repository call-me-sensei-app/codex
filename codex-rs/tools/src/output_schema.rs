//! Shares immutable output schema storage and materializes private JSON for consumers.

use crate::mcp_call_tool_result_output_schema;
use serde_json::Map;
use serde_json::Value;
use std::sync::Arc;

/// Immutable output schema that shares an MCP tool's structured result schema
/// until a consumer needs the complete call-result envelope.
#[derive(Debug, Clone)]
pub struct ToolOutputSchema(OutputSchemaStorage);

#[derive(Debug, Clone)]
enum OutputSchemaStorage {
    Json(Arc<Value>),
    McpCallToolResult(Option<Arc<Map<String, Value>>>),
}

impl ToolOutputSchema {
    pub(crate) fn from_mcp_output_schema(
        structured_content: Option<Arc<Map<String, Value>>>,
    ) -> Self {
        Self(OutputSchemaStorage::McpCallToolResult(structured_content))
    }

    /// Materialize the schema for consumers that traverse JSON values.
    pub fn to_value(&self) -> Value {
        match &self.0 {
            OutputSchemaStorage::Json(schema) => schema.as_ref().clone(),
            OutputSchemaStorage::McpCallToolResult(structured_content) => {
                mcp_call_tool_result_output_schema(Value::Object(
                    structured_content.as_deref().cloned().unwrap_or_default(),
                ))
            }
        }
    }

    /// Wire-order-sensitive equality (exact JSON object key order under `preserve_order`).
    pub fn exact_wire_eq(&self, other: &Self) -> bool {
        fn value_exact_eq(a: &Value, b: &Value) -> bool {
            match (a, b) {
                (Value::Object(am), Value::Object(bm)) => map_exact_eq(am, bm),
                (Value::Array(aa), Value::Array(ba)) => {
                    aa.len() == ba.len()
                        && aa.iter().zip(ba.iter()).all(|(av, bv)| value_exact_eq(av, bv))
                }
                _ => a == b,
            }
        }
        fn map_exact_eq(am: &Map<String, Value>, bm: &Map<String, Value>) -> bool {
            am.len() == bm.len()
                && am
                    .iter()
                    .zip(bm.iter())
                    .all(|((ak, av), (bk, bv))| ak == bk && value_exact_eq(av, bv))
        }
        match (&self.0, &other.0) {
            (OutputSchemaStorage::Json(left), OutputSchemaStorage::Json(right)) => {
                Arc::ptr_eq(left, right) || value_exact_eq(left, right)
            }
            (
                OutputSchemaStorage::McpCallToolResult(left),
                OutputSchemaStorage::McpCallToolResult(right),
            ) => match (left, right) {
                (Some(left), Some(right)) => {
                    Arc::ptr_eq(left, right) || map_exact_eq(left, right)
                }
                (None, None) => true,
                (Some(schema), None) | (None, Some(schema)) => schema.is_empty(),
            },
            (OutputSchemaStorage::Json(left), OutputSchemaStorage::McpCallToolResult(_)) => {
                value_exact_eq(left, &other.to_value())
            }
            (OutputSchemaStorage::McpCallToolResult(_), OutputSchemaStorage::Json(right)) => {
                value_exact_eq(&self.to_value(), right)
            }
        }
    }

    /// Consume the schema, reusing uniquely owned JSON and cloning shared storage.
    pub fn into_value(self) -> Value {
        match self.0 {
            OutputSchemaStorage::Json(schema) => Arc::unwrap_or_clone(schema),
            OutputSchemaStorage::McpCallToolResult(structured_content) => {
                mcp_call_tool_result_output_schema(Value::Object(
                    structured_content
                        .map(Arc::unwrap_or_clone)
                        .unwrap_or_default(),
                ))
            }
        }
    }
}

impl From<Value> for ToolOutputSchema {
    fn from(value: Value) -> Self {
        Self(OutputSchemaStorage::Json(Arc::new(value)))
    }
}

impl PartialEq for ToolOutputSchema {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (OutputSchemaStorage::Json(left), OutputSchemaStorage::Json(right)) => left == right,
            (
                OutputSchemaStorage::McpCallToolResult(left),
                OutputSchemaStorage::McpCallToolResult(right),
            ) => match (left, right) {
                (Some(left), Some(right)) => left == right,
                (None, None) => true,
                (Some(schema), None) | (None, Some(schema)) => schema.is_empty(),
            },
            (OutputSchemaStorage::Json(left), OutputSchemaStorage::McpCallToolResult(_)) => {
                left.as_ref() == &other.to_value()
            }
            (OutputSchemaStorage::McpCallToolResult(_), OutputSchemaStorage::Json(right)) => {
                &self.to_value() == right.as_ref()
            }
        }
    }
}

#[cfg(test)]
#[path = "output_schema_tests.rs"]
mod tests;
