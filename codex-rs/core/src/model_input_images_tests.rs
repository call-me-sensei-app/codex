use super::*;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_protocol::ResponseItemId;
use pretty_assertions::assert_eq;

fn data_url(bytes: &[u8]) -> String {
    format!("data:image/png;base64,{}", BASE64_STANDARD.encode(bytes))
}

const THREAD: &str = "thread-model-input-images-tests";

fn hex_sha256(bytes: &[u8]) -> String {
    hex(&sha256(bytes))
}

fn tool_output_with_images(id: Option<&str>, call_id: &str, images: &[&[u8]]) -> ResponseItem {
    let mut content = vec![FunctionCallOutputContentItem::InputText {
        text: "rendered".to_string(),
    }];
    content.extend(
        images
            .iter()
            .map(|bytes| FunctionCallOutputContentItem::InputImage {
                image: ImageReference::Inline {
                    image_url: data_url(bytes).into(),
                },
                detail: None,
            }),
    );
    ResponseItem::CustomToolCallOutput {
        id: id.map(|id| ResponseItemId::from_server(id.to_string())),
        call_id: call_id.to_string(),
        name: None,
        output: FunctionCallOutputPayload::from_content_items(content),
        internal_chat_message_metadata_passthrough: None,
    }
}

fn user_message_with_image(id: Option<&str>, bytes: &[u8]) -> ResponseItem {
    ResponseItem::Message {
        encrypted_content: None,
        id: id.map(|id| ResponseItemId::from_server(id.to_string())),
        role: "user".to_string(),
        content: vec![
            ContentItem::InputText {
                text: "look".to_string(),
            },
            ContentItem::InputImage {
                image: ImageReference::Inline {
                    image_url: data_url(bytes).into(),
                },
                detail: None,
            },
        ],
        phase: None,
        status: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

#[test]
fn reports_each_image_once_with_its_item_and_position() {
    let tracker = ModelInputImageTracker::default();
    let history = vec![
        user_message_with_image(Some("msg_1"), b"user picture"),
        tool_output_with_images(
            Some("ctco_1"),
            "call-1",
            &[b"first render", b"second render"],
        ),
    ];

    let reported = tracker.take_new_images(THREAD, &history);
    assert_eq!(
        reported,
        vec![
            ModelInputImage {
                item_id: Some("msg_1".to_string()),
                call_id: None,
                content_index: 1,
                sha256: hex_sha256(b"user picture"),
                source_sha256: None,
            },
            ModelInputImage {
                item_id: Some("ctco_1".to_string()),
                call_id: Some("call-1".to_string()),
                content_index: 1,
                sha256: hex_sha256(b"first render"),
                source_sha256: None,
            },
            ModelInputImage {
                item_id: Some("ctco_1".to_string()),
                call_id: Some("call-1".to_string()),
                content_index: 2,
                sha256: hex_sha256(b"second render"),
                source_sha256: None,
            },
        ]
    );

    // The same history in a later request: nothing new.
    assert_eq!(tracker.take_new_images(THREAD, &history), Vec::new());

    // A later tool output: only its picture.
    let mut longer = history;
    longer.push(tool_output_with_images(
        Some("ctco_2"),
        "call-2",
        &[b"third render"],
    ));
    assert_eq!(
        tracker.take_new_images(THREAD, &longer),
        vec![ModelInputImage {
            item_id: Some("ctco_2".to_string()),
            call_id: Some("call-2".to_string()),
            content_index: 1,
            sha256: hex_sha256(b"third render"),
            source_sha256: None,
        }]
    );
}

#[test]
fn text_only_input_reports_nothing() {
    let tracker = ModelInputImageTracker::default();
    let history = vec![
        tool_output_with_images(Some("ctco_1"), "call-1", &[]),
        ResponseItem::FunctionCallOutput {
            id: Some(ResponseItemId::from_server("fco_1".to_string())),
            call_id: Some("call-2".to_string()),
            name: None,
            namespace: None,
            output: FunctionCallOutputPayload::from_text(data_url(b"a data URL as text")),
            internal_chat_message_metadata_passthrough: None,
        },
    ];
    assert_eq!(tracker.take_new_images(THREAD, &history), Vec::new());
}

#[test]
fn a_function_call_output_without_an_item_id_is_keyed_by_its_call_id() {
    let tracker = ModelInputImageTracker::default();
    let history = vec![ResponseItem::FunctionCallOutput {
        id: None,
        call_id: Some("call-9".to_string()),
        name: None,
        namespace: None,
        output: FunctionCallOutputPayload::from_content_items(vec![
            FunctionCallOutputContentItem::InputImage {
                image: ImageReference::Inline {
                    image_url: data_url(b"function picture").into(),
                },
                detail: None,
            },
        ]),
        internal_chat_message_metadata_passthrough: None,
    }];

    assert_eq!(
        tracker.take_new_images(THREAD, &history),
        vec![ModelInputImage {
            item_id: None,
            call_id: Some("call-9".to_string()),
            content_index: 0,
            sha256: hex_sha256(b"function picture"),
            source_sha256: None,
        }]
    );
    assert_eq!(tracker.take_new_images(THREAD, &history), Vec::new());
}

#[test]
fn an_item_without_ids_is_keyed_by_its_picture() {
    let tracker = ModelInputImageTracker::default();
    let history = vec![user_message_with_image(None, b"anonymous picture")];
    assert_eq!(tracker.take_new_images(THREAD, &history).len(), 1);
    assert_eq!(tracker.take_new_images(THREAD, &history), Vec::new());

    // A different picture at the same position of another anonymous message is new.
    let other = vec![user_message_with_image(None, b"another picture")];
    assert_eq!(tracker.take_new_images(THREAD, &other).len(), 1);
}

#[test]
fn sessions_report_independently() {
    let history = vec![tool_output_with_images(
        Some("ctco_1"),
        "call-1",
        &[b"shared render"],
    )];
    assert_eq!(
        ModelInputImageTracker::default()
            .take_new_images(THREAD, &history)
            .len(),
        1
    );
    assert_eq!(
        ModelInputImageTracker::default()
            .take_new_images(THREAD, &history)
            .len(),
        1
    );
}

#[test]
fn a_re_encoded_picture_names_its_source() {
    let source = b"picture as the tool returned it (model_input_images_tests)";
    let prepared = b"picture as Codex resized it (model_input_images_tests)";
    record_prepared_image_source(placement("call-1", 1), &data_url(source), prepared);

    let tracker = ModelInputImageTracker::default();
    let reported = tracker.take_new_images(
        THREAD,
        &[tool_output_with_images(
            Some("ctco_1"),
            "call-1",
            &[prepared],
        )],
    );
    assert_eq!(
        reported,
        vec![ModelInputImage {
            item_id: Some("ctco_1".to_string()),
            call_id: Some("call-1".to_string()),
            content_index: 1,
            sha256: hex_sha256(prepared),
            source_sha256: Some(hex_sha256(source)),
        }]
    );
}

#[test]
fn unchanged_bytes_record_no_source() {
    let bytes = b"picture passed through unchanged (model_input_images_tests)";
    record_prepared_image_source(placement("call-1", 1), &data_url(bytes), bytes);
    assert_eq!(
        prepared_image_source(placement("call-1", 1), &sha256(bytes)),
        None
    );
}

fn placement(carrier: &str, content_index: usize) -> ImagePlacement<'_> {
    ImagePlacement {
        thread_id: THREAD,
        carrier,
        content_index,
    }
}

/// Two pictures with the same pixels but different metadata re-encode to the same bytes: each
/// placement still names its own source, and the prepared bytes alone name none.
#[test]
fn identical_prepared_bytes_from_two_sources_name_each_placement_source() {
    let first_source = b"render, saved at 10:00 (identical_prepared_bytes test)";
    let second_source = b"render, saved at 10:01 (identical_prepared_bytes test)";
    let prepared = b"the same render re-encoded (identical_prepared_bytes test)";
    record_prepared_image_source(placement("call-a", 1), &data_url(first_source), prepared);
    record_prepared_image_source(placement("call-b", 1), &data_url(second_source), prepared);

    let tracker = ModelInputImageTracker::default();
    let reported = tracker.take_new_images(
        THREAD,
        &[
            tool_output_with_images(None, "call-a", &[prepared]),
            tool_output_with_images(None, "call-b", &[prepared]),
        ],
    );
    assert_eq!(
        reported
            .iter()
            .map(|image| (image.call_id.clone(), image.source_sha256.clone()))
            .collect::<Vec<_>>(),
        vec![
            (Some("call-a".to_string()), Some(hex_sha256(first_source))),
            (Some("call-b".to_string()), Some(hex_sha256(second_source))),
        ]
    );
    // Placed somewhere preparation did not record: ambiguous, so no source rather than a
    // wrong one.
    assert_eq!(
        prepared_image_source(placement("call-c", 1), &sha256(prepared)),
        None
    );
}

/// A picture found where preparation did not place it (here, another thread) is still named by
/// its prepared bytes when only one source produced them.
#[test]
fn an_unrecorded_placement_falls_back_to_a_unique_source() {
    let source = b"one source only (unrecorded_placement test)";
    let prepared = b"its re-encoding (unrecorded_placement test)";
    record_prepared_image_source(placement("call-1", 1), &data_url(source), prepared);
    assert_eq!(
        prepared_image_source(
            ImagePlacement {
                thread_id: "another thread",
                carrier: "call-9",
                content_index: 3,
            },
            &sha256(prepared)
        ),
        Some(sha256(source))
    );
}

/// The same placement recorded with two sources (an id-less message position reused) gives none.
#[test]
fn a_placement_with_two_sources_names_none() {
    let prepared = b"re-encoded twice at one place (two_sources test)";
    record_prepared_image_source(
        placement("", 1),
        &data_url(b"first (two_sources)"),
        prepared,
    );
    record_prepared_image_source(
        placement("", 1),
        &data_url(b"second (two_sources)"),
        prepared,
    );
    assert_eq!(
        prepared_image_source(placement("", 1), &sha256(prepared)),
        None
    );
}

#[test]
fn the_source_table_is_bounded() {
    let mut sources = PreparedSources::default();
    for index in 0..(MAX_PREPARED_SOURCES + 10) {
        sources.insert(
            placement("call-1", index),
            sha256(&index.to_le_bytes()),
            sha256(b"source"),
        );
    }
    for table in [
        (
            sources.by_placement.sources.len(),
            sources.by_placement.order.len(),
        ),
        (
            sources.by_prepared.sources.len(),
            sources.by_prepared.order.len(),
        ),
    ] {
        assert_eq!(table, (MAX_PREPARED_SOURCES, MAX_PREPARED_SOURCES));
    }
    let first = sha256(&0usize.to_le_bytes());
    let last = sha256(&(MAX_PREPARED_SOURCES + 9).to_le_bytes());
    assert_eq!(sources.source(placement("call-1", 0), &first), None);
    assert_eq!(
        sources.source(placement("call-1", MAX_PREPARED_SOURCES + 9), &last),
        Some(sha256(b"source"))
    );
}

#[test]
fn a_picture_is_reported_once_per_call() {
    let tracker = ModelInputImageTracker::default();
    // The same picture twice in one output: one delivery for that call.
    let first = vec![tool_output_with_images(
        Some("ctco_1"),
        "call-1",
        &[b"same render", b"same render"],
    )];
    assert_eq!(
        tracker.take_new_images(THREAD, &first),
        vec![ModelInputImage {
            item_id: Some("ctco_1".to_string()),
            call_id: Some("call-1".to_string()),
            content_index: 1,
            sha256: hex_sha256(b"same render"),
            source_sha256: None,
        }]
    );
    // The same picture from another call is that call's delivery.
    let mut second = first;
    second.push(tool_output_with_images(
        Some("ctco_2"),
        "call-2",
        &[b"same render"],
    ));
    assert_eq!(
        tracker.take_new_images(THREAD, &second),
        vec![ModelInputImage {
            item_id: Some("ctco_2".to_string()),
            call_id: Some("call-2".to_string()),
            content_index: 1,
            sha256: hex_sha256(b"same render"),
            source_sha256: None,
        }]
    );
}

#[test]
fn different_content_at_a_reported_position_is_new() {
    let tracker = ModelInputImageTracker::default();
    let before = vec![tool_output_with_images(
        Some("ctco_1"),
        "call-1",
        &[b"draft"],
    )];
    assert_eq!(tracker.take_new_images(THREAD, &before).len(), 1);
    let after = vec![tool_output_with_images(
        Some("ctco_1"),
        "call-1",
        &[b"final render"],
    )];
    assert_eq!(
        tracker
            .take_new_images(THREAD, &after)
            .into_iter()
            .map(|image| image.sha256)
            .collect::<Vec<_>>(),
        vec![hex_sha256(b"final render")]
    );
}

/// The memo tells same-length pictures apart: a different picture of the same length at a
/// reported position is new, whether it differs early, late or throughout.
#[test]
fn a_same_length_picture_at_a_reported_position_is_new() {
    let base = vec![7u8; 64 * 1024];
    let mut late = base.clone();
    *late.last_mut().expect("non-empty") = 8;
    let mut early = base.clone();
    early[0] = 9;
    let tracker = ModelInputImageTracker::default();
    let mut seen = Vec::new();
    for picture in [&base, &late, &early] {
        let reported = tracker.take_new_images(
            THREAD,
            &[tool_output_with_images(
                Some("ctco_1"),
                "call-1",
                &[picture.as_slice()],
            )],
        );
        seen.push(
            reported
                .into_iter()
                .map(|image| image.sha256)
                .collect::<Vec<_>>(),
        );
    }
    assert_eq!(
        seen,
        vec![
            vec![hex_sha256(&base)],
            vec![hex_sha256(&late)],
            vec![hex_sha256(&early)],
        ]
    );
}

#[test]
fn the_fingerprint_covers_both_ends_of_a_long_url() {
    let url = data_url(&vec![1u8; 300_000]);
    let mut changed_end = url.clone().into_bytes();
    let last = changed_end.len() - 3;
    changed_end[last] = if changed_end[last] == b'A' {
        b'B'
    } else {
        b'A'
    };
    let changed_end = String::from_utf8(changed_end).expect("ascii");
    assert_eq!(url.len(), changed_end.len());
    assert_ne!(url_fingerprint(&url), url_fingerprint(&changed_end));
    assert_eq!(url_fingerprint(&url), url_fingerprint(&url.clone()));
}

#[test]
fn only_model_output_or_completion_shows_the_input_was_consumed() {
    use crate::client_common::ResponseEvent;
    let consumed = [
        ResponseEvent::OutputTextDelta("hi".to_string()),
        ResponseEvent::ReasoningSummaryPartAdded { summary_index: 0 },
        ResponseEvent::ReasoningContentDelta {
            delta: "thinking".to_string(),
            content_index: 0,
        },
        ResponseEvent::ToolCallInputDelta {
            item_id: "item".to_string(),
            call_id: None,
            delta: "{".to_string(),
        },
        ResponseEvent::Completed {
            interrupted: false,
            response_id: "resp".to_string(),
            engine_timing: None,
            token_usage: None,
            usage_metadata: None,
            reasoning_removals: None,
            end_turn: None,
        },
    ];
    assert!(consumed.iter().all(event_shows_input_consumed));
    let not_consumed = [
        ResponseEvent::Created {
            response_id: Some("resp".to_string()),
        },
        ResponseEvent::ServerModel("gpt".to_string()),
        ResponseEvent::ServerReasoningIncluded(true),
        ResponseEvent::ModelsEtag("etag".to_string()),
    ];
    assert!(!not_consumed.iter().any(event_shows_input_consumed));
}
