//! Where an `exec` cell went wrong, for the error the model reads.
//!
//! The code-mode host compiles each cell as the module `exec_main.mjs` and reports a failure as the
//! error's `stack` text. A runtime error's stack names the position (`at exec_main.mjs:3:12`), but a
//! syntax error's carries only the message (`SyntaxError: missing ) after argument list`), so a
//! model has to guess where its typo is. [`script_error_location`] finds the position (from the
//! stack, or by parsing the cell with tree-sitter's JavaScript grammar when the host reported a
//! syntax error without one) and renders it like `node --check`: the line and column, the source
//! line, and a caret under the column. The host's own text is never changed; callers append the
//! block to it.

use std::ops::Range;

use tree_sitter::Node;
use tree_sitter::Parser;

/// The module name the code-mode host gives a cell (`codex-code-mode-runtime`'s `exec_main.mjs`).
const CELL_RESOURCE: &str = "exec_main.mjs";
/// Longest excerpt shown for one source line; longer lines are cut around the column.
const MAX_EXCERPT_CHARS: usize = 120;

/// The location block for `error_text`, the host's text for a failed cell whose source was
/// `source`, or `None` when no position can be named.
///
/// `line_offset` counts the lines the model wrote above `source` (the `// @exec:` pragma line,
/// which is not sent to the host), so the reported line numbers are those of the cell as written.
pub fn script_error_location(error_text: &str, source: &str, line_offset: usize) -> Option<String> {
    let location =
        stack_location(error_text, source).or_else(|| syntax_error_location(error_text, source))?;
    Some(render(source, &location, line_offset))
}

/// A position in the cell: 0-based line and 0-based column in characters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Position {
    line: usize,
    column: usize,
}

#[derive(Debug, PartialEq, Eq)]
struct Location {
    at: Position,
    /// The opening delimiter the parser found unclosed, when the error is a missing closer.
    unclosed: Option<(String, Position)>,
}

/// The first stack frame in the cell (`at exec_main.mjs:LINE:COLUMN`, V8's 1-based line and
/// UTF-16 column), as a position in `source`.
fn stack_location(error_text: &str, source: &str) -> Option<Location> {
    let marker = format!("{CELL_RESOURCE}:");
    error_text
        .lines()
        .filter(|line| line.trim_start().starts_with("at "))
        .find_map(|frame| {
            let after = frame.split(marker.as_str()).nth(1)?;
            let mut numbers = after.split(':');
            let line = leading_number(numbers.next()?)?;
            let column = leading_number(numbers.next()?)?;
            let text = source.split('\n').nth(line.checked_sub(1)?)?;
            let column = char_index_of_utf16_column(text, column.checked_sub(1)?);
            Some(Location {
                at: Position {
                    line: line - 1,
                    column,
                },
                unclosed: None,
            })
        })
}

fn leading_number(text: &str) -> Option<usize> {
    let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn char_index_of_utf16_column(line: &str, utf16_column: usize) -> usize {
    let mut units = 0;
    for (index, character) in line.chars().enumerate() {
        if units >= utf16_column {
            return index;
        }
        units += character.len_utf16();
    }
    line.chars().count()
}

/// For a compile-time syntax error (no stack frame), the first error tree-sitter's JavaScript
/// grammar finds in `source`. `None` when the host reported something else or the grammar accepts
/// the cell (an early error such as a redeclared binding is not a parse error).
fn syntax_error_location(error_text: &str, source: &str) -> Option<Location> {
    if !error_text.trim_start().starts_with("SyntaxError") {
        return None;
    }
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_javascript::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(source, /*old_tree*/ None)?;
    let root = tree.root_node();
    if !root.has_error() {
        return None;
    }
    let node = first_error_node(root)?;
    if node.is_missing() {
        // A missing token sits right after the last good one; the parser stopped at the next
        // token, which is where V8 points too.
        let at = position_of(source, skip_whitespace(source, node.start_byte()));
        let unclosed =
            unclosed_opener(node).map(|(text, range)| (text, position_of(source, range.start)));
        return Some(Location { at, unclosed });
    }
    let node = innermost_error(node);
    match unmatched_opener(node) {
        // The region ends with an opener the parser could not use: that opener is the unexpected
        // token (`for (...; i++ {`).
        Some((_, opener)) if opener.end == node.end_byte() => Some(Location {
            at: position_of(source, opener.start),
            unclosed: None,
        }),
        // An opener whose group never closed: the parser gave up where the group should have
        // ended (`text(String(1);` inside a block).
        Some((text, opener)) => Some(Location {
            at: position_of(source, skip_whitespace(source, node.end_byte())),
            unclosed: Some((text, position_of(source, opener.start))),
        }),
        None => Some(Location {
            at: position_of(source, node.start_byte()),
            unclosed: None,
        }),
    }
}

/// The first ERROR or MISSING node in document order, found without recursion.
fn first_error_node(root: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if node.is_error() || node.is_missing() {
            return Some(node);
        }
        if node.has_error() && cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return None;
            }
        }
    }
}

/// For a missing `)`, `]` or `}`, the last matching opener before it in the same parent node.
fn unclosed_opener(missing: Node<'_>) -> Option<(String, Range<usize>)> {
    let openers: &[&str] = match missing.kind() {
        ")" => &["("],
        "]" => &["["],
        "}" => &["{", "${"],
        _ => return None,
    };
    let parent = missing.parent()?;
    let mut cursor = parent.walk();
    let children: Vec<Node<'_>> = parent.children(&mut cursor).collect();
    children
        .iter()
        .take_while(|child| child.id() != missing.id())
        .filter(|child| !child.is_missing() && openers.contains(&child.kind()))
        .last()
        .map(|opener| (opener.kind().to_string(), opener.byte_range()))
}

/// The first ERROR inside an ERROR region, when there is one: the narrower region is closer to
/// where parsing failed.
fn innermost_error(mut node: Node<'_>) -> Node<'_> {
    while let Some(inner) = first_error_node_below(node) {
        if inner.is_missing() {
            break;
        }
        node = inner;
    }
    node
}

fn first_error_node_below(node: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .filter(|child| child.is_error() || child.has_error())
        .find_map(|child| {
            if child.is_error() || child.is_missing() {
                Some(child)
            } else {
                first_error_node(child)
            }
        })
}

/// The innermost opener among an ERROR node's own tokens that has no closer of its kind after it.
fn unmatched_opener(error: Node<'_>) -> Option<(String, Range<usize>)> {
    let mut cursor = error.walk();
    let mut open: Vec<Node<'_>> = Vec::new();
    for child in error.children(&mut cursor) {
        let opener = match child.kind() {
            "(" | "[" | "{" | "${" => {
                open.push(child);
                continue;
            }
            ")" => "(",
            "]" => "[",
            "}" => "{",
            _ => continue,
        };
        if open
            .last()
            .is_some_and(|last| last.kind() == opener || (opener == "{" && last.kind() == "${"))
        {
            open.pop();
        }
    }
    open.last()
        .map(|opener| (opener.kind().to_string(), opener.byte_range()))
}

fn skip_whitespace(source: &str, byte: usize) -> usize {
    let rest = source.get(byte..).unwrap_or_default();
    byte + (rest.len() - rest.trim_start().len())
}

fn position_of(source: &str, byte: usize) -> Position {
    let mut byte = byte.min(source.len());
    while !source.is_char_boundary(byte) {
        byte -= 1;
    }
    let before = &source[..byte];
    let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
    Position {
        line: before.matches('\n').count(),
        column: before[line_start..].chars().count(),
    }
}

/// `Line L, column C of the cell:`, the source line (and the one above it when that line is
/// blank), a caret under the column, and the unclosed opener when there is one.
fn render(source: &str, location: &Location, line_offset: usize) -> String {
    let lines: Vec<&str> = source
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let at = location.at;
    let shown_line = |line: usize| line + 1 + line_offset;
    let target = lines.get(at.line).copied().unwrap_or_default();
    let mut excerpt = Vec::new();
    if target.trim().is_empty()
        && let Some(previous) = at.line.checked_sub(1).and_then(|line| lines.get(line))
    {
        excerpt.push((shown_line(at.line - 1), clip(previous, 0).0));
    }
    let (shown, caret_padding) = clip(target, at.column);
    excerpt.push((shown_line(at.line), shown));
    let width = shown_line(at.line).to_string().len();

    let mut out = format!(
        "\n\nLine {}, column {} of the cell:\n",
        shown_line(at.line),
        at.column + 1
    );
    for (number, text) in &excerpt {
        out.push_str(&format!("  {number:>width$} | {text}\n"));
    }
    out.push_str(&format!("  {:width$} | {caret_padding}^\n", ""));
    if let Some((opener, position)) = &location.unclosed {
        out.push_str(&format!(
            "  (the `{opener}` at line {}, column {} is not closed)\n",
            shown_line(position.line),
            position.column + 1
        ));
    }
    out.truncate(out.trim_end().len());
    out
}

/// The line as shown (cut to [`MAX_EXCERPT_CHARS`] around `column`, with `…` where it was cut)
/// and the padding that puts a caret under `column` (tabs kept, so the caret lines up).
fn clip(line: &str, column: usize) -> (String, String) {
    let characters: Vec<char> = line.chars().collect();
    let column = column.min(characters.len());
    let (start, end) = if characters.len() <= MAX_EXCERPT_CHARS {
        (0, characters.len())
    } else {
        let start = column
            .saturating_sub(MAX_EXCERPT_CHARS / 2)
            .min(characters.len() - MAX_EXCERPT_CHARS);
        (start, start + MAX_EXCERPT_CHARS)
    };
    let mut shown = String::new();
    let mut padding = String::new();
    if start > 0 {
        shown.push('…');
        padding.push(' ');
    }
    shown.extend(&characters[start..end]);
    if end < characters.len() {
        shown.push('…');
    }
    padding.extend(
        characters[start..column]
            .iter()
            .map(|character| if *character == '\t' { '\t' } else { ' ' }),
    );
    (shown, padding)
}

#[cfg(test)]
mod tests;
