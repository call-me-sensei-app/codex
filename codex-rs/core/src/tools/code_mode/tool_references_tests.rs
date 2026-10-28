use super::MAX_TOOL_NAME_BYTES;
use super::MAX_TOOL_NAMES_PER_CALL;
use super::ToolReferenceConsumer;
use super::ToolReferenceScanner;
use codex_protocol::protocol::EventMsg;
use pretty_assertions::assert_eq;

fn scan(chunks: &[&str]) -> Vec<String> {
    let mut scanner = ToolReferenceScanner::default();
    chunks
        .iter()
        .flat_map(|chunk| scanner.push(chunk))
        .collect()
}

fn scan_whole(source: &str) -> Vec<String> {
    scan(&[source])
}

/// Every way of cutting `source` into two chunks, and byte by byte, finds what one chunk finds.
fn assert_split_invariant(source: &str, expected: &[&str]) {
    let expected: Vec<String> = expected.iter().map(ToString::to_string).collect();
    assert_eq!(scan_whole(source), expected, "whole: {source:?}");
    for cut in 0..=source.len() {
        if !source.is_char_boundary(cut) {
            continue;
        }
        let (head, tail) = source.split_at(cut);
        assert_eq!(scan(&[head, tail]), expected, "cut at {cut}: {source:?}");
    }
    let chars: Vec<String> = source.chars().map(String::from).collect();
    let chars: Vec<&str> = chars.iter().map(String::as_str).collect();
    assert_eq!(scan(&chars), expected, "char by char: {source:?}");
}

#[test]
fn a_call_is_found_however_the_stream_splits_it() {
    assert_split_invariant(
        "const r = await tools.angle_start({ parts: [] });\ntext(r);",
        &["angle_start"],
    );
    assert_split_invariant("await tools.more__job_status({})", &["more__job_status"]);
    assert_split_invariant("await tools [ \"scene__render\" ] ({})", &["scene__render"]);
    assert_split_invariant("tools['a$b_1'](1)", &["a$b_1"]);
}

#[test]
fn each_name_is_reported_once_per_call_in_order_of_first_call() {
    assert_eq!(
        scan_whole(
            "await tools.move_object({}); await tools.more__job_status({});\n\
             for (const p of parts) { await tools.move_object(p); }\n\
             await tools.more__job_status({});"
        ),
        vec!["move_object", "more__job_status"]
    );
    // Across chunks too: the second mention, in a later chunk, is not reported again.
    assert_eq!(
        scan(&["tools.a(1); tools.", "b(2); tools.a", "(3); tools.c(4)"]),
        vec!["a", "b", "c"]
    );
}

#[test]
fn whitespace_between_the_tokens_is_allowed() {
    assert_eq!(
        scan_whole("tools\n  .move_object\n  (\n{})"),
        vec!["move_object"]
    );
    assert_eq!(scan_whole("tools .x ("), vec!["x"]);
}

#[test]
fn a_name_not_called_is_not_reported() {
    for source in [
        "const f = tools.move_object;",     // a reference, not a call
        "tools.move_object.call(null, {})", // a member of it is called
        "tools.move_object?.({})",          // optional call: not recognised
        "mytools.move_object({})",          // another object
        "a.tools.move_object({})",          // a member chain
        "toolsx.move_object({})",           // a longer identifier
        "$tools.move_object({})",
        "_tools.move_object({})",
        "tools[name]({})",            // a computed name
        "tools[\"move-object\"]({})", // not an identifier
        "tools[\"\"]({})",
        "tools.(1)",
        "tools.1x(1)",
        "\u{e9}tools.move_object({})", // a non-ASCII identifier
        "tools.mov\u{e9}_object({})",
    ] {
        assert_eq!(scan_whole(source), Vec::<String>::new(), "{source:?}");
    }
}

#[test]
fn a_call_written_in_a_string_or_comment_is_reported_too() {
    // Lexical by design (module docs): the client learns of a possible call, not a certain one.
    assert_eq!(
        scan_whole("// later: tools.move_object({})\ntext(\"tools.render_scene()\");"),
        vec!["move_object", "render_scene"]
    );
    // Without a call's parenthesis, a mention is not.
    assert_eq!(
        scan_whole("// see tools.move_object\ntext('tools.x')"),
        Vec::<String>::new()
    );
}

#[test]
fn a_candidate_that_fails_does_not_hide_the_next_one() {
    assert_eq!(scan_whole("tools.a.b(); tools.c()"), vec!["c"]);
    assert_eq!(scan_whole("tools.a tools.b()"), vec!["b"]);
    assert_eq!(scan_whole("tooltools.x(); (tools.y())"), vec!["y"]);
    assert_eq!(scan_whole("[tools.x()]"), vec!["x"]);
}

#[test]
fn memory_is_bounded_by_the_longest_name_and_the_names_reported() {
    let long = "x".repeat(MAX_TOOL_NAME_BYTES + 1);
    assert_eq!(scan_whole(&format!("tools.{long}()")), Vec::<String>::new());
    let fits = "y".repeat(MAX_TOOL_NAME_BYTES);
    assert_eq!(scan_whole(&format!("tools.{fits}()")), vec![fits]);

    let mut scanner = ToolReferenceScanner::default();
    let source: String = (0..MAX_TOOL_NAMES_PER_CALL + 10)
        .map(|index| format!("tools.t{index}();"))
        .collect();
    let found = scanner.push(&source);
    assert_eq!(found.len(), MAX_TOOL_NAMES_PER_CALL);
    assert_eq!(found.last().map(String::as_str), Some("t255"));
    assert_eq!(
        scanner.push("tools.t0(); tools.another();"),
        Vec::<String>::new()
    );
    assert!(scanner.name.capacity() <= MAX_TOOL_NAME_BYTES.next_power_of_two());
}

#[test]
fn the_consumer_sends_nothing_unless_enabled_and_names_the_call() {
    let mut consumer = ToolReferenceConsumer::default();
    assert!(
        consumer
            .consume(/*enabled*/ false, "exec-1".to_string(), "tools.a(")
            .is_none()
    );
    assert!(
        consumer
            .consume(/*enabled*/ true, "exec-1".to_string(), "await tools.b")
            .is_none()
    );
    let Some(EventMsg::CodeModeToolReferenced(event)) = consumer.consume(
        /*enabled*/ true,
        "exec-1".to_string(),
        "({}); tools.c(); tools.b()",
    ) else {
        panic!("expected a CodeModeToolReferenced event");
    };
    assert_eq!(event.call_id, "exec-1");
    assert_eq!(event.tools, vec!["b", "c"]);
    assert!(
        consumer
            .consume(
                /*enabled*/ true,
                "exec-1".to_string(),
                "tools.b(); tools.c()"
            )
            .is_none()
    );
}
