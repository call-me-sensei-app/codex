use pretty_assertions::assert_eq;

use super::*;

/// The host's text for a compile-time error: V8's message, no stack frame.
fn syntax(message: &str) -> String {
    format!("SyntaxError: {message}")
}

fn located(error_text: &str, source: &str) -> (usize, usize) {
    let location = stack_location(error_text, source)
        .or_else(|| syntax_error_location(error_text, source))
        .expect("a location");
    (location.at.line + 1, location.at.column + 1)
}

#[test]
fn unclosed_paren_points_after_the_argument_list_and_names_the_opener() {
    let source = "const a = 1;\ntext(String(a);\ntext('after');";
    assert_eq!(
        script_error_location(&syntax("missing ) after argument list"), source, 0).as_deref(),
        Some(concat!(
            "\n\nLine 2, column 15 of the cell:\n",
            "  2 | text(String(a);\n",
            "    |               ^\n",
            "  (the `(` at line 2, column 5 is not closed)",
        ))
    );
}

#[test]
fn unclosed_bracket_points_at_the_token_that_ends_the_array() {
    let source = "const xs = [1, 2, 3;\ntext(String(xs.length));";
    assert_eq!(
        script_error_location(&syntax("Unexpected token ';'"), source, 0).as_deref(),
        Some(concat!(
            "\n\nLine 1, column 20 of the cell:\n",
            "  1 | const xs = [1, 2, 3;\n",
            "    |                    ^\n",
            "  (the `[` at line 1, column 12 is not closed)",
        ))
    );
}

#[test]
fn missing_comma_between_arguments() {
    // V8 marks the first argument (`'a'`), as tree-sitter does.
    assert_eq!(
        located(&syntax("missing ) after argument list"), "text('a' 'b');"),
        (1, 6)
    );
}

#[test]
fn bad_arrow_function_points_at_the_split_arrow() {
    let source = "const add = (a, b) = > a + b;\ntext(String(add(1, 2)));";
    assert_eq!(
        script_error_location(&syntax("Invalid left-hand side in assignment"), source, 0)
            .as_deref(),
        Some(concat!(
            "\n\nLine 1, column 20 of the cell:\n",
            "  1 | const add = (a, b) = > a + b;\n",
            "    |                    ^",
        ))
    );
}

#[test]
fn arrow_function_with_a_missing_body_brace() {
    let source = "const f = (x) => {\n  return x * 2;\n\ntext(String(f(2)));";
    let block =
        script_error_location(&syntax("Unexpected end of input"), source, 0).expect("a location");
    assert!(
        block.contains("(the `{` at line 1, column 18 is not closed)"),
        "{block}"
    );
}

#[test]
fn unterminated_string_points_at_its_quote() {
    let source = "const name = 'Cube;\ntext(name);";
    assert_eq!(
        script_error_location(&syntax("Invalid or unexpected token"), source, 0).as_deref(),
        Some(concat!(
            "\n\nLine 1, column 14 of the cell:\n",
            "  1 | const name = 'Cube;\n",
            "    |              ^",
        ))
    );
}

#[test]
fn multi_line_cell_reports_the_line_inside_the_cell() {
    let source = "const spec = {\n  kind: 'cube',\n  size: 2\n  name: 'Box',\n};\ntext(JSON.stringify(spec));";
    // V8 says line 4 (`name`, the token it could not accept); the parser marks the value just
    // before it, where the comma is missing. Either way the model sees the two lines involved.
    assert_eq!(
        located(&syntax("Unexpected identifier 'name'"), source),
        (3, 9)
    );
}

#[test]
fn template_literal_substitution_error_points_at_the_closing_brace() {
    let source = "const n = 3;\ntext(`count: ${n + }`);";
    assert_eq!(
        script_error_location(&syntax("Unexpected token '}'"), source, 0).as_deref(),
        Some(concat!(
            "\n\nLine 2, column 20 of the cell:\n",
            "  2 | text(`count: ${n + }`);\n",
            "    |                    ^",
        ))
    );
}

#[test]
fn unterminated_template_points_at_its_backtick() {
    let source = "const n = 3;\ntext(`count: ${n}\ntext('x');";
    assert_eq!(located(&syntax("Unexpected end of input"), source), (2, 6));
}

#[test]
fn end_of_input_shows_the_last_line_and_the_unclosed_block() {
    let source = "if (true) {\n  text('a');\n";
    assert_eq!(
        script_error_location(&syntax("Unexpected end of input"), source, 0).as_deref(),
        Some(concat!(
            "\n\nLine 3, column 1 of the cell:\n",
            "  2 |   text('a');\n",
            "  3 | \n",
            "    | ^\n",
            "  (the `{` at line 1, column 11 is not closed)",
        ))
    );
}

#[test]
fn runtime_type_error_uses_the_stack_frame() {
    let source = "const value = null;\nconst s = 'ok';\ntext(value.name);";
    let error =
        "TypeError: Cannot read properties of null (reading 'name')\n    at exec_main.mjs:3:12";
    assert_eq!(
        script_error_location(error, source, 0).as_deref(),
        Some(concat!(
            "\n\nLine 3, column 12 of the cell:\n",
            "  3 | text(value.name);\n",
            "    |            ^",
        ))
    );
}

#[test]
fn runtime_error_in_a_function_uses_the_first_frame_in_the_cell() {
    let source = "function area(box) {\n  return box.w * box.h;\n}\ntext(String(area(undefined)));";
    let error = concat!(
        "TypeError: Cannot read properties of undefined (reading 'w')\n",
        "    at area (exec_main.mjs:2:14)\n",
        "    at exec_main.mjs:4:13"
    );
    assert_eq!(located(error, source), (2, 14));
}

#[test]
fn runtime_syntax_error_from_json_parse_points_at_the_call() {
    let source = "const raw = '{\"a\": 1,}';\nconst value = JSON.parse(raw);";
    let error = concat!(
        "SyntaxError: Expected double-quoted property name in JSON at position 9 (line 1 column 10)\n",
        "    at JSON.parse (<anonymous>)\n",
        "    at exec_main.mjs:2:20"
    );
    assert_eq!(located(error, source), (2, 20));
}

#[test]
fn pragma_line_counts_in_the_reported_line_numbers() {
    // The host never sees the `// @exec:` line, so its line 2 is the model's line 3.
    let source = "const o = undefined;\ntext(o.x);";
    let error =
        "TypeError: Cannot read properties of undefined (reading 'x')\n    at exec_main.mjs:2:8";
    assert_eq!(
        script_error_location(error, source, 1).as_deref(),
        Some(concat!(
            "\n\nLine 3, column 8 of the cell:\n",
            "  3 | text(o.x);\n",
            "    |        ^",
        ))
    );
}

#[test]
fn utf16_columns_become_character_columns() {
    // `😀` is two UTF-16 units in V8's column and one character in the excerpt.
    let source = "const s = '😀'; s.missing();";
    let error = "TypeError: s.missing is not a function\n    at exec_main.mjs:1:20";
    assert_eq!(located(error, source), (1, 19));
}

#[test]
fn long_lines_are_cut_around_the_column() {
    let source = format!("const xs = [{}, oops oops];", "1, ".repeat(100));
    let block = script_error_location(&syntax("Unexpected identifier 'oops'"), &source, 0)
        .expect("a location");
    let lines: Vec<&str> = block.lines().collect();
    let excerpt = lines[3].trim_start_matches("  1 | ");
    let caret = lines[4].trim_start_matches("    | ");
    assert!(excerpt.starts_with('…'), "{block}");
    assert!(excerpt.chars().count() <= MAX_EXCERPT_CHARS + 2, "{block}");
    let caret_column = caret.chars().count() - 1;
    assert_eq!(excerpt.chars().nth(caret_column), Some('o'), "{block}");
}

#[test]
fn tabs_stay_tabs_so_the_caret_lines_up() {
    let source = "if (true) {\n\ttext(String(1);\n}";
    let block = script_error_location(&syntax("missing ) after argument list"), source, 0)
        .expect("a location");
    assert!(
        block.contains("  2 | \ttext(String(1);\n    | \t              ^"),
        "{block}"
    );
}

#[test]
fn errors_without_a_position_are_left_alone() {
    let source = "text('fine');";
    // A thrown non-error value, a host failure and an early error the grammar accepts.
    assert_eq!(script_error_location("boom", source, 0), None);
    assert_eq!(
        script_error_location(
            "failed to serialize JavaScript value: reserved JSON object key",
            source,
            0
        ),
        None
    );
    assert_eq!(
        script_error_location(
            &syntax("Identifier 'x' has already been declared"),
            "let x = 1;\nlet x = 2;",
            0
        ),
        None
    );
}

#[test]
fn frames_outside_the_cell_are_ignored() {
    let error = "Error: tool failed\n    at callTool (tools.mjs:10:3)";
    assert_eq!(script_error_location(error, "await tools.x();", 0), None);
}

#[test]
fn crlf_sources_render_without_carriage_returns() {
    let source = "const a = 1;\r\ntext(String(a);\r\n";
    let block = script_error_location(&syntax("missing ) after argument list"), source, 0)
        .expect("a location");
    assert!(!block.contains('\r'), "{block:?}");
    assert!(block.contains("  2 | text(String(a);\n"), "{block}");
}

#[test]
fn opener_left_at_the_end_of_an_error_is_the_unexpected_token() {
    // `for (...; i++ {`: V8 marks the `{` where the `)` belongs.
    let source = "for (let i = 0; i < 3; i++ {\n  text(String(i));\n}";
    assert_eq!(located(&syntax("Unexpected token '{'"), source), (1, 28));
}

#[test]
fn unclosed_call_inside_a_block_names_its_opener() {
    let source = "if (ok) {\n  text(String(1);\n}";
    let block = script_error_location(&syntax("missing ) after argument list"), source, 0)
        .expect("a location");
    assert!(
        block.starts_with("\n\nLine 2, column 17 of the cell:\n  2 |   text(String(1);\n"),
        "{block}"
    );
    assert!(
        block.ends_with("(the `(` at line 2, column 7 is not closed)"),
        "{block}"
    );
}
