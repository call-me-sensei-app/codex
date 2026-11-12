use super::*;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn declares_functions_freeform_and_namespaced_tools() {
    let tools = vec![
        json!({"type": "function", "name": "get_scene", "description": "Reads the scene.",
               "strict": true, "parameters": {"type": "object", "properties": {"depth": {"type": "integer"}},
                                              "required": ["depth"], "additionalProperties": false}}),
        json!({"type": "custom", "name": "apply_patch", "description": "Edits files.",
               "format": {"type": "grammar", "syntax": "lark", "definition": "start: patch"}}),
        json!({"type": "namespace", "name": "mcp__blender__", "description": "Blender tools",
               "tools": [{"type": "function", "name": "render", "description": "Renders.",
                          "strict": false, "parameters": {"type": "object", "properties": {}}}]}),
        json!({"type": "web_search", "external_web_access": true}),
        json!({"type": "tool_search", "execution": "client", "description": "", "parameters": {}}),
    ];

    let (declarations, table) = function_declarations(&tools);

    assert_eq!(
        declarations,
        vec![
            json!({"name": "get_scene", "description": "Reads the scene.",
                   "parametersJsonSchema": {"type": "object", "properties": {"depth": {"type": "integer"}},
                                            "required": ["depth"], "additionalProperties": false}}),
            json!({"name": "apply_patch", "description": "Edits files.",
                   "parametersJsonSchema": {"type": "object", "required": ["input"], "properties": {"input": {
                       "type": "string",
                       "description": "The tool's raw input, sent verbatim (not JSON-encoded beyond this \
string). It must match this lark grammar:\nstart: patch"}}}}),
            json!({"name": "mcp__blender__render", "description": "Renders.",
                   "parametersJsonSchema": {"type": "object", "properties": {}}}),
        ]
    );
    assert_eq!(
        table.target("apply_patch"),
        ToolTarget {
            name: "apply_patch".to_string(),
            namespace: None,
            kind: ToolKind::Freeform
        }
    );
    assert_eq!(
        table.target("mcp__blender__render"),
        ToolTarget {
            name: "render".to_string(),
            namespace: Some("mcp__blender__".to_string()),
            kind: ToolKind::Function
        }
    );
    assert_eq!(
        table.gemini_name(Some("mcp__blender__"), "render"),
        "mcp__blender__render"
    );
}

#[test]
fn undeclared_calls_come_back_as_plain_functions() {
    let (_, table) = function_declarations(&[]);
    assert_eq!(
        table.target("made_up"),
        ToolTarget {
            name: "made_up".to_string(),
            namespace: None,
            kind: ToolKind::Function
        }
    );
}

#[test]
fn names_are_valid_for_gemini_and_stay_distinct() {
    assert_eq!(encode_name(None, "exec"), "exec");
    assert_eq!(encode_name(Some("functions"), "exec"), "functions.exec");

    let sanitized = encode_name(Some("extension/"), "do it");
    assert!(sanitized.starts_with("extension_do_it_"), "{sanitized}");
    let other = encode_name(Some("extension/"), "do_it");
    assert_ne!(sanitized, other);

    let long = "a".repeat(100);
    let encoded = encode_name(Some("mcp__server__"), &long);
    assert_eq!(encoded.len(), 64);
    assert_ne!(encoded, encode_name(Some("mcp__server__"), &"a".repeat(99)));
    assert_eq!(encoded, encode_name(Some("mcp__server__"), &long), "stable");

    assert!(encode_name(None, "9lives").starts_with("_9lives"));
    for name in [sanitized, encoded] {
        assert!(
            name.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')),
            "{name}"
        );
    }
}

#[test]
fn colliding_declarations_get_distinct_names_both_ways() {
    let tools = vec![
        json!({"type": "namespace", "name": "a", "tools": [
            {"type": "function", "name": "b", "description": "", "parameters": null}]}),
        json!({"type": "function", "name": "a.b", "description": "", "parameters": null}),
    ];
    let (declarations, table) = function_declarations(&tools);
    let names: Vec<&str> = declarations
        .iter()
        .filter_map(|declaration| declaration["name"].as_str())
        .collect();
    assert_eq!(names, vec!["a.b", "a.b_2"]);
    assert!(declarations[0].get("parametersJsonSchema").is_none());
    assert_eq!(table.target("a.b").namespace.as_deref(), Some("a"));
    assert_eq!(table.target("a.b_2").name, "a.b");
    assert_eq!(table.gemini_name(None, "a.b"), "a.b_2");
}
