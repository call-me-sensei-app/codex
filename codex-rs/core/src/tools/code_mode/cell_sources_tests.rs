//! Checks that a failed cell's error gains its position and that a cell's source is kept only
//! while it may still report an error.

use super::*;
use pretty_assertions::assert_eq;

#[test]
fn syntax_error_gains_the_line_column_and_caret() {
    let source = CellSource::new("text(String(1);", "text(String(1);");
    assert_eq!(
        source.annotate_error("SyntaxError: missing ) after argument list".to_string()),
        concat!(
            "SyntaxError: missing ) after argument list\n\n",
            "Line 1, column 15 of the cell:\n",
            "  1 | text(String(1);\n",
            "    |               ^\n",
            "  (the `(` at line 1, column 5 is not closed)",
        )
    );
}

#[test]
fn pragma_line_is_counted_in_the_reported_line() {
    let input = "// @exec: {\"yield_time_ms\": 10}\nconst o = undefined;\ntext(o.x);";
    let source = CellSource::new(input, "const o = undefined;\ntext(o.x);");
    let annotated = source.annotate_error(
        "TypeError: Cannot read properties of undefined (reading 'x')\n    at exec_main.mjs:2:8"
            .to_string(),
    );
    assert!(
        annotated.ends_with("Line 3, column 8 of the cell:\n  3 | text(o.x);\n    |        ^"),
        "{annotated}"
    );
}

#[test]
fn errors_without_a_position_are_unchanged() {
    let source = CellSource::new("text('fine');", "text('fine');");
    assert_eq!(
        source.annotate_error("exec cell 999999 not found".to_string()),
        "exec cell 999999 not found"
    );
}

#[test]
fn sources_are_kept_until_forgotten_and_bounded() {
    let sources = CellSources::default();
    let first = CellId::new("1".to_string());
    sources.remember(&first, Arc::new(CellSource::new("a", "a")));
    assert_eq!(
        sources.get(&first).as_deref(),
        Some(&CellSource::new("a", "a"))
    );
    sources.forget(&first);
    assert_eq!(sources.get(&first), None);

    for index in 0..=MAX_REMEMBERED_CELLS {
        sources.remember(
            &CellId::new(index.to_string()),
            Arc::new(CellSource::new("b", "b")),
        );
    }
    assert_eq!(sources.get(&CellId::new("0".to_string())), None);
    assert!(
        sources
            .get(&CellId::new(MAX_REMEMBERED_CELLS.to_string()))
            .is_some()
    );
}
