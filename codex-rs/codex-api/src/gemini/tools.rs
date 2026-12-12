//! Codex tool declarations as Gemini function declarations.
//!
//! Codex builds its tools in the Responses shape: `function` tools with a JSON schema, freeform
//! `custom` tools that take one raw string (code mode's `exec`, `apply_patch`), and `namespace`
//! groups of both. Gemini only has function declarations, so a freeform tool becomes a function
//! with one required string argument, `input`, whose description carries the tool's grammar. The
//! table built here maps each Gemini name back to the Codex tool, so a call is reported as the
//! item kind Codex dispatches (`function_call` or `custom_tool_call`) with its namespace intact.

use serde_json::Value;
use serde_json::json;
use std::collections::HashMap;
use tracing::debug;

/// Gemini's documented limit for a function name.
const MAX_NAME_LEN: usize = 64;
/// The single argument a freeform tool takes.
pub(crate) const FREEFORM_ARGUMENT: &str = "input";

/// How Codex expects a call to a declared tool to come back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolKind {
    Function,
    Freeform,
}

/// The Codex identity behind a Gemini function name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolTarget {
    pub(crate) name: String,
    pub(crate) namespace: Option<String>,
    pub(crate) kind: ToolKind,
}

/// Gemini function names for the tools of one request, in both directions.
#[derive(Debug, Clone, Default)]
pub(crate) struct ToolTable {
    by_gemini_name: HashMap<String, ToolTarget>,
    by_codex_name: HashMap<(Option<String>, String), String>,
}

impl ToolTable {
    /// The Codex tool a Gemini function call names. An undeclared name (the model invented one)
    /// is reported as a plain function call under that name, so Codex answers it with its own
    /// unknown-tool error instead of the stream failing.
    pub(crate) fn target(&self, gemini_name: &str) -> ToolTarget {
        self.by_gemini_name
            .get(gemini_name)
            .cloned()
            .unwrap_or_else(|| ToolTarget {
                name: gemini_name.to_string(),
                namespace: None,
                kind: ToolKind::Function,
            })
    }

    /// The Gemini name for a Codex tool, as declared in this request or as it would be declared.
    pub(crate) fn gemini_name(&self, namespace: Option<&str>, name: &str) -> String {
        self.by_codex_name
            .get(&(namespace.map(str::to_string), name.to_string()))
            .cloned()
            .unwrap_or_else(|| encode_name(namespace, name))
    }

    fn insert(&mut self, target: ToolTarget) -> String {
        let base = encode_name(target.namespace.as_deref(), &target.name);
        let mut gemini_name = base.clone();
        let mut suffix = 2;
        while self.by_gemini_name.contains_key(&gemini_name) {
            gemini_name = with_suffix(&base, &format!("_{suffix}"));
            suffix += 1;
        }
        self.by_codex_name.insert(
            (target.namespace.clone(), target.name.clone()),
            gemini_name.clone(),
        );
        self.by_gemini_name.insert(gemini_name.clone(), target);
        gemini_name
    }
}

/// Converts the Responses tool list into Gemini `functionDeclarations` and their name table.
///
/// Tools Gemini cannot run on the client side (hosted web search, tool search, image generation,
/// local shell) are left out; Angelo's Gemini threads use none of them.
pub(crate) fn function_declarations(tools: &[Value]) -> (Vec<Value>, ToolTable) {
    let mut table = ToolTable::default();
    let mut declarations = Vec::new();
    for tool in tools {
        declare(tool, None, &mut table, &mut declarations);
    }
    (declarations, table)
}

fn declare(
    tool: &Value,
    namespace: Option<&str>,
    table: &mut ToolTable,
    declarations: &mut Vec<Value>,
) {
    let kind = tool.get("type").and_then(Value::as_str).unwrap_or_default();
    match kind {
        "function" | "custom" => {
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                return;
            };
            let description = tool
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let (tool_kind, parameters) = if kind == "function" {
                (ToolKind::Function, tool.get("parameters").cloned())
            } else {
                (ToolKind::Freeform, Some(freeform_parameters(tool)))
            };
            let gemini_name = table.insert(ToolTarget {
                name: name.to_string(),
                namespace: namespace.map(str::to_string),
                kind: tool_kind,
            });
            let mut declaration = json!({"name": gemini_name, "description": description});
            if let Some(parameters) = parameters.filter(|parameters| !parameters.is_null()) {
                declaration["parametersJsonSchema"] = parameters;
            }
            declarations.push(declaration);
        }
        "namespace" => {
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                return;
            };
            for inner in tool
                .get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                declare(inner, Some(name), table, declarations);
            }
        }
        other => debug!(
            tool_type = other,
            "Gemini wire omits a tool it cannot declare"
        ),
    }
}

/// A freeform tool's single string argument, described with the tool's input grammar.
fn freeform_parameters(tool: &Value) -> Value {
    let format = tool.get("format");
    let format_type = format
        .and_then(|format| format.get("type"))
        .and_then(Value::as_str);
    let syntax = format
        .and_then(|format| format.get("syntax"))
        .and_then(Value::as_str);
    let definition = format
        .and_then(|format| format.get("definition"))
        .and_then(Value::as_str)
        .filter(|definition| !definition.trim().is_empty());
    let description = match (format_type, definition) {
        (Some("grammar"), Some(definition)) => format!(
            "The tool's raw input, sent verbatim (not JSON-encoded beyond this string). It must \
match this {} grammar:\n{definition}",
            syntax.unwrap_or("formal")
        ),
        _ => "The tool's raw input, sent verbatim.".to_string(),
    };
    json!({
        "type": "object",
        "properties": {FREEFORM_ARGUMENT: {"type": "string", "description": description}},
        "required": [FREEFORM_ARGUMENT],
    })
}

/// A Gemini-valid function name for a (possibly namespaced) Codex tool: ASCII letters, digits,
/// `_`, `.` and `-`, at most 64 characters, starting with a letter or underscore.
pub(crate) fn encode_name(namespace: Option<&str>, name: &str) -> String {
    let joined = match namespace {
        Some(namespace) if namespace.ends_with(['_', '.', '-', '/']) => {
            format!("{namespace}{name}")
        }
        Some(namespace) => format!("{namespace}.{name}"),
        None => name.to_string(),
    };
    let mut sanitized: String = joined
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect();
    if !sanitized.starts_with(|character: char| character.is_ascii_alphabetic() || character == '_')
    {
        sanitized.insert(0, '_');
    }
    if sanitized != joined || sanitized.len() > MAX_NAME_LEN {
        // Distinct Codex names that sanitize or truncate alike keep distinct Gemini names. FNV-1a
        // keeps the name the same in every build, so a resumed thread's history still matches.
        let digest = joined.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
            (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
        });
        return with_suffix(&sanitized, &format!("_{digest:08x}"));
    }
    sanitized
}

fn with_suffix(base: &str, suffix: &str) -> String {
    let keep = MAX_NAME_LEN.saturating_sub(suffix.len()).min(base.len());
    format!("{}{suffix}", &base[..keep])
}

#[cfg(test)]
#[path = "tools_tests.rs"]
mod tests;
