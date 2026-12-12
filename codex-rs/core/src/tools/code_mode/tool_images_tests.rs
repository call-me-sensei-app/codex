//! Which images a cell's response gains, keeps and drops, and how the script's text changes.

use super::*;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ImageDetail;
use pretty_assertions::assert_eq;

/// Two different 1x1 PNGs.
const RED: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
const BLUE: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYPj/HwADAgH/eL9GtQAAAABJRU5ErkJggg==";

fn cell(id: &str) -> CellId {
    CellId::new(id.to_string())
}

fn image(url: &str, detail: Option<ImageDetail>) -> FunctionCallOutputContentItem {
    FunctionCallOutputContentItem::InputImage {
        image: ImageReference::Inline {
            image_url: url.to_string(),
        },
        detail,
    }
}

fn text(text: &str) -> FunctionCallOutputContentItem {
    FunctionCallOutputContentItem::InputText {
        text: text.to_string(),
    }
}

/// A dynamic tool's result as core returns it: text, then its images (detail from the client).
fn tool_result(images: &[&str]) -> ResponseInputItem {
    let mut items = vec![text("{\"success\":true}")];
    items.extend(
        images
            .iter()
            .map(|url| image(url, Some(DEFAULT_IMAGE_DETAIL))),
    );
    ResponseInputItem::FunctionCallOutput {
        call_id: "exec-1".to_string(),
        output: FunctionCallOutputPayload::from_content_items(items),
    }
}

/// What the script would see: the result's text and data URLs joined by "\n".
fn as_script_string(images: &[&str]) -> String {
    std::iter::once("{\"success\":true}")
        .chain(images.iter().copied())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A model whose image preparation keeps every inline data URL at any detail.
fn accepts_all() -> ImageAcceptance {
    ImageAcceptance {
        mode: ImagePreparationMode::with_unified_budget(true),
        supports_original_detail: true,
    }
}

/// A model that refuses detail `low` and may or may not take detail `original`.
fn detail_based(supports_original_detail: bool) -> ImageAcceptance {
    ImageAcceptance {
        mode: ImagePreparationMode::with_unified_budget(false),
        supports_original_detail,
    }
}

fn respond(
    store: &ToolImages,
    cell_id: &str,
    turn_id: &str,
    items: Vec<FunctionCallOutputContentItem>,
) -> Vec<FunctionCallOutputContentItem> {
    respond_with(store, cell_id, turn_id, 0, accepts_all(), items)
}

fn respond_with(
    store: &ToolImages,
    cell_id: &str,
    turn_id: &str,
    history_version: u64,
    acceptance: ImageAcceptance,
    mut items: Vec<FunctionCallOutputContentItem>,
) -> Vec<FunctionCallOutputContentItem> {
    let context = DeliveryContext {
        turn_id,
        history_version,
        acceptance,
    };
    store.take(&cell(cell_id), context).apply(&mut items);
    items
}

#[test]
fn an_image_the_script_never_forwards_is_appended_once() {
    let store = ToolImages::default();
    store.capture(&cell("1"), tool_result(&[RED, BLUE]));
    assert_eq!(
        respond(&store, "1", "turn", vec![text("done")]),
        vec![
            text("done"),
            image(RED, Some(DEFAULT_IMAGE_DETAIL)),
            image(BLUE, Some(DEFAULT_IMAGE_DETAIL)),
        ]
    );
    // Taken: the cell's next response gains nothing more.
    assert_eq!(
        respond(&store, "1", "turn", vec![text("more")]),
        vec![text("more")]
    );
}

#[test]
fn a_script_that_forwards_is_unchanged() {
    let store = ToolImages::default();
    store.capture(&cell("1"), tool_result(&[RED, BLUE]));
    let forwarded = vec![
        text("{\"success\":true}"),
        image(RED, Some(ImageDetail::Low)),
        image(BLUE, Some(ImageDetail::High)),
    ];
    assert_eq!(respond(&store, "1", "turn", forwarded.clone()), forwarded);
}

#[test]
fn a_partial_forward_gains_only_the_missing_image() {
    let store = ToolImages::default();
    store.capture(&cell("1"), tool_result(&[RED, BLUE]));
    assert_eq!(
        respond(
            &store,
            "1",
            "turn",
            vec![image(RED, Some(ImageDetail::Low))]
        ),
        vec![
            image(RED, Some(ImageDetail::Low)),
            image(BLUE, Some(DEFAULT_IMAGE_DETAIL)),
        ]
    );
}

#[test]
fn a_later_forward_of_a_delivered_image_is_dropped() {
    let store = ToolImages::default();
    store.capture(&cell("1"), tool_result(&[RED]));
    // The yield carries the image; the script forwards it on the next wait, or from another cell
    // that load()s it, and the model does not get it twice. A second forward in one response is
    // dropped too.
    assert_eq!(
        respond(&store, "1", "turn", vec![text("working")]),
        vec![text("working"), image(RED, Some(DEFAULT_IMAGE_DETAIL))]
    );
    assert_eq!(
        respond(
            &store,
            "1",
            "turn",
            vec![image(RED, None), text("done"), image(RED, None)]
        ),
        vec![text("done")]
    );
    assert_eq!(
        respond(&store, "2", "turn", vec![image(RED, None)]),
        Vec::new()
    );
}

#[test]
fn images_not_from_a_listed_tool_are_never_touched() {
    let store = ToolImages::default();
    // No listed tool's image this turn: even a repeated image() stays.
    let items = vec![image(BLUE, None), image(BLUE, None)];
    assert_eq!(respond(&store, "1", "turn", items.clone()), items);
    // After a listed tool's image is delivered, other images still pass, repeats included.
    store.capture(&cell("1"), tool_result(&[RED]));
    assert_eq!(
        respond(&store, "1", "turn", items),
        vec![
            image(BLUE, None),
            image(BLUE, None),
            image(RED, Some(DEFAULT_IMAGE_DETAIL)),
        ]
    );
}

#[test]
fn a_new_turn_starts_with_nothing_delivered() {
    let store = ToolImages::default();
    store.capture(&cell("1"), tool_result(&[RED]));
    respond(&store, "1", "turn-1", Vec::new());
    assert_eq!(
        respond(&store, "1", "turn-2", vec![image(RED, None)]),
        vec![image(RED, None)]
    );
}

#[test]
fn the_same_image_twice_is_appended_once() {
    let store = ToolImages::default();
    store.capture(&cell("1"), tool_result(&[RED]));
    store.capture(&cell("1"), tool_result(&[RED, RED]));
    assert_eq!(
        respond(&store, "1", "turn", Vec::new()),
        vec![image(RED, Some(DEFAULT_IMAGE_DETAIL))]
    );
}

#[test]
fn a_result_without_detail_gets_the_default() {
    let store = ToolImages::default();
    store.capture(
        &cell("1"),
        ResponseInputItem::FunctionCallOutput {
            call_id: "exec-1".to_string(),
            output: FunctionCallOutputPayload::from_content_items(vec![image(RED, None)]),
        },
    );
    assert_eq!(
        respond(&store, "1", "turn", Vec::new()),
        vec![image(RED, Some(DEFAULT_IMAGE_DETAIL))]
    );
}

#[test]
fn a_text_result_or_a_text_only_result_captures_nothing() {
    let store = ToolImages::default();
    store.capture(
        &cell("1"),
        ResponseInputItem::FunctionCallOutput {
            call_id: "exec-1".to_string(),
            output: FunctionCallOutputPayload::from_text(RED.to_string()),
        },
    );
    store.capture(&cell("1"), tool_result(&[]));
    assert_eq!(respond(&store, "1", "turn", Vec::new()), Vec::new());
}

#[test]
fn text_of_the_result_gets_the_placeholder_and_nothing_else_changes() {
    let store = ToolImages::default();
    store.capture(&cell("1"), tool_result(&[RED, BLUE]));
    // text(view), and the same inside JSON.
    let view = as_script_string(&[RED, BLUE]);
    let json = serde_json::to_string(&serde_json::json!({ "view": view })).expect("json");
    assert_eq!(
        respond(&store, "1", "turn", vec![text(&view), text(&json)]),
        vec![
            text("{\"success\":true}\n[image delivered]\n[image delivered]"),
            text("{\"view\":\"{\\\"success\\\":true}\\n[image delivered]\\n[image delivered]\"}"),
            image(RED, Some(DEFAULT_IMAGE_DETAIL)),
            image(BLUE, Some(DEFAULT_IMAGE_DETAIL)),
        ]
    );
}

#[test]
fn other_data_urls_in_text_stay() {
    let delivered = HashSet::from([data_url_sha256(RED).expect("valid")]);
    for unchanged in [
        format!("blue {BLUE} stays"),
        // Cut short, so its bytes are not the delivered image's.
        format!("{} cut", &RED[..RED.len() - 8]),
        // Run into other base64 characters, so not exactly the delivered bytes.
        format!("{RED}y"),
        format!("{RED}{RED}"),
        "data:".to_string(),
        "data:image/png;base64,".to_string(),
        "data: not a url, at all".to_string(),
        "no url at all".to_string(),
    ] {
        assert_eq!(
            replace_delivered_data_urls(&unchanged, |digest| delivered.contains(digest)),
            None,
            "{unchanged}"
        );
    }
    let mixed = format!("a {RED} b {BLUE} c {RED}");
    assert_eq!(
        replace_delivered_data_urls(&mixed, |digest| delivered.contains(digest)),
        Some(format!("a [image delivered] b {BLUE} c [image delivered]"))
    );
    assert_eq!(replace_delivered_data_urls(&mixed, |_| false), None);
}

#[test]
fn placeholders_only_differ_from_the_text_at_the_exact_data_url() {
    // Property: undoing each replacement gives back the original text byte for byte.
    let delivered = HashSet::from([data_url_sha256(RED).expect("valid")]);
    for original in [
        RED.to_string(),
        format!("x{RED} y"),
        format!("{RED}\n{RED}"),
        format!("\"{RED}\",\n{BLUE}\n{RED}=="),
        format!("héllo ✓ {RED} ✓"),
    ] {
        let replaced = replace_delivered_data_urls(&original, |digest| delivered.contains(digest))
            .expect("replaced");
        assert_eq!(
            replaced.replace(DELIVERED_IMAGE_PLACEHOLDER, RED),
            original,
            "{original}"
        );
    }
}

#[test]
fn forgotten_cells_keep_nothing_and_the_store_is_bounded() {
    let store = ToolImages::default();
    store.capture(&cell("1"), tool_result(&[RED]));
    store.forget(&cell("1"));
    assert_eq!(respond(&store, "1", "turn", Vec::new()), Vec::new());

    for index in 0..=MAX_REMEMBERED_CELLS {
        store.capture(&cell(&index.to_string()), tool_result(&[RED]));
    }
    assert_eq!(respond(&store, "0", "turn", Vec::new()), Vec::new());
    assert_eq!(
        respond(
            &store,
            &MAX_REMEMBERED_CELLS.to_string(),
            "turn",
            Vec::new()
        ),
        vec![image(RED, Some(DEFAULT_IMAGE_DETAIL))]
    );
}

#[test]
fn a_history_rewrite_lets_a_delivered_image_reach_the_model_again() {
    let store = ToolImages::default();
    store.capture(&cell("1"), tool_result(&[RED]));
    respond(&store, "1", "turn", Vec::new());
    let relook = vec![text(&format!("look again: {RED}")), image(RED, None)];
    // Same history: a repeat.
    assert_eq!(
        respond_with(&store, "2", "turn", 0, accepts_all(), relook.clone()),
        vec![text("look again: [image delivered]")]
    );
    // Compaction or rollback rewrote history, which may no longer hold the picture: the script's
    // image() reaches the model and its text keeps the data URL.
    assert_eq!(
        respond_with(&store, "3", "turn", 1, accepts_all(), relook.clone()),
        relook
    );
}

#[test]
fn a_kept_image_is_appended_again_after_a_history_rewrite() {
    let store = ToolImages::default();
    store.capture(&cell("1"), tool_result(&[RED]));
    respond(&store, "1", "turn", Vec::new());
    store.capture(&cell("1"), tool_result(&[RED]));
    assert_eq!(
        respond_with(&store, "1", "turn", 1, accepts_all(), Vec::new()),
        vec![image(RED, Some(DEFAULT_IMAGE_DETAIL))]
    );
}

#[test]
fn a_forward_from_another_cell_delivers_the_kept_image_once() {
    let store = ToolImages::default();
    // Cell A yielded before its listed call returned; the result is kept for A's next response.
    store.capture(&cell("A"), tool_result(&[RED]));
    // Cell B load()s the result and forwards it first.
    assert_eq!(
        respond(&store, "B", "turn", vec![image(RED, None)]),
        vec![image(RED, None)]
    );
    // A's next response must not carry it again.
    assert_eq!(
        respond(&store, "A", "turn", vec![text("done")]),
        vec![text("done")]
    );
}

#[test]
fn a_forward_preparation_refuses_does_not_count_as_the_delivery() {
    let store = ToolImages::default();
    store.capture(&cell("1"), tool_result(&[RED]));
    // Detail low becomes a placeholder on a detail-based model, so the model never sees that copy:
    // the kept one is appended, and the script's item is left for preparation to report.
    let low = image(RED, Some(ImageDetail::Low));
    assert_eq!(
        respond_with(
            &store,
            "1",
            "turn",
            0,
            detail_based(true),
            vec![low.clone()]
        ),
        vec![low, image(RED, Some(DEFAULT_IMAGE_DETAIL))]
    );
}

#[test]
fn a_kept_image_with_a_refused_detail_is_sent_at_the_default() {
    let store = ToolImages::default();
    store.capture(
        &cell("1"),
        ResponseInputItem::FunctionCallOutput {
            call_id: "exec-1".to_string(),
            output: FunctionCallOutputPayload::from_content_items(vec![image(
                RED,
                Some(ImageDetail::Low),
            )]),
        },
    );
    assert_eq!(
        respond_with(&store, "1", "turn", 0, detail_based(true), Vec::new()),
        vec![image(RED, Some(DEFAULT_IMAGE_DETAIL))]
    );
    // A model that takes detail low gets the tool's own detail.
    let store = ToolImages::default();
    store.capture(
        &cell("1"),
        ResponseInputItem::FunctionCallOutput {
            call_id: "exec-1".to_string(),
            output: FunctionCallOutputPayload::from_content_items(vec![image(
                RED,
                Some(ImageDetail::Low),
            )]),
        },
    );
    assert_eq!(
        respond(&store, "1", "turn", Vec::new()),
        vec![image(RED, Some(ImageDetail::Low))]
    );
}

#[test]
fn a_repeat_at_a_higher_detail_reaches_the_model_once() {
    let store = ToolImages::default();
    store.capture(&cell("1"), tool_result(&[RED]));
    let acceptance = detail_based(true);
    respond_with(&store, "1", "turn", 0, acceptance, Vec::new());
    let zoom = image(RED, Some(ImageDetail::Original));
    // Delivered at high; the script asks for the original to zoom in.
    assert_eq!(
        respond_with(&store, "2", "turn", 0, acceptance, vec![zoom.clone()]),
        vec![zoom.clone()]
    );
    // Now delivered at its most detailed: any repeat is dropped.
    assert_eq!(
        respond_with(
            &store,
            "2",
            "turn",
            0,
            acceptance,
            vec![zoom, image(RED, Some(ImageDetail::High)), image(RED, None)]
        ),
        Vec::new()
    );
}

#[test]
fn original_detail_a_model_cannot_take_is_no_higher() {
    let store = ToolImages::default();
    store.capture(&cell("1"), tool_result(&[RED]));
    let acceptance = detail_based(false);
    respond_with(&store, "1", "turn", 0, acceptance, Vec::new());
    // Sanitizing turns original into the default for this model, so it is a plain repeat.
    assert_eq!(
        respond_with(
            &store,
            "2",
            "turn",
            0,
            acceptance,
            vec![image(RED, Some(ImageDetail::Original))]
        ),
        Vec::new()
    );
}
