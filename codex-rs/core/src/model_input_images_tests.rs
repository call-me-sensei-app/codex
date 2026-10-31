use super::*;
use codex_protocol::ResponseItemId;
use pretty_assertions::assert_eq;

fn data_url(bytes: &[u8]) -> String {
    format!("data:image/png;base64,{}", BASE64_STANDARD.encode(bytes))
}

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
                    image_url: data_url(bytes),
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
                    image_url: data_url(bytes),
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

    let reported = tracker.take_new_images(&history);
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
    assert_eq!(tracker.take_new_images(&history), Vec::new());

    // A later tool output: only its picture.
    let mut longer = history;
    longer.push(tool_output_with_images(
        Some("ctco_2"),
        "call-2",
        &[b"third render"],
    ));
    assert_eq!(
        tracker.take_new_images(&longer),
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
    assert_eq!(tracker.take_new_images(&history), Vec::new());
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
                    image_url: data_url(b"function picture"),
                },
                detail: None,
            },
        ]),
        internal_chat_message_metadata_passthrough: None,
    }];

    assert_eq!(
        tracker.take_new_images(&history),
        vec![ModelInputImage {
            item_id: None,
            call_id: Some("call-9".to_string()),
            content_index: 0,
            sha256: hex_sha256(b"function picture"),
            source_sha256: None,
        }]
    );
    assert_eq!(tracker.take_new_images(&history), Vec::new());
}

#[test]
fn an_item_without_ids_is_keyed_by_its_picture() {
    let tracker = ModelInputImageTracker::default();
    let history = vec![user_message_with_image(None, b"anonymous picture")];
    assert_eq!(tracker.take_new_images(&history).len(), 1);
    assert_eq!(tracker.take_new_images(&history), Vec::new());

    // A different picture at the same position of another anonymous message is new.
    let other = vec![user_message_with_image(None, b"another picture")];
    assert_eq!(tracker.take_new_images(&other).len(), 1);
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
            .take_new_images(&history)
            .len(),
        1
    );
    assert_eq!(
        ModelInputImageTracker::default()
            .take_new_images(&history)
            .len(),
        1
    );
}

#[test]
fn a_re_encoded_picture_names_its_source() {
    let source = b"picture as the tool returned it (model_input_images_tests)";
    let prepared = b"picture as Codex resized it (model_input_images_tests)";
    record_prepared_image_source(&data_url(source), prepared);

    let tracker = ModelInputImageTracker::default();
    let reported = tracker.take_new_images(&[tool_output_with_images(
        Some("ctco_1"),
        "call-1",
        &[prepared],
    )]);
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
    record_prepared_image_source(&data_url(bytes), bytes);
    assert_eq!(prepared_image_source(&sha256(bytes)), None);
}

#[test]
fn the_source_table_is_bounded() {
    let mut sources = PreparedSources::default();
    for index in 0..(MAX_PREPARED_SOURCES + 10) {
        let index = index.to_le_bytes();
        sources.insert(sha256(&index), sha256(b"source"));
    }
    assert_eq!(sources.by_prepared.len(), MAX_PREPARED_SOURCES);
    assert_eq!(sources.order.len(), MAX_PREPARED_SOURCES);
    assert!(
        !sources
            .by_prepared
            .contains_key(&sha256(&0usize.to_le_bytes()))
    );
    assert!(
        sources
            .by_prepared
            .contains_key(&sha256(&(MAX_PREPARED_SOURCES + 9).to_le_bytes()))
    );
}

#[test]
fn data_urls_decode_only_when_base64() {
    assert_eq!(
        decode_base64_data_url("DATA:image/png;BASE64,aGk="),
        Some(b"hi".to_vec())
    );
    assert_eq!(decode_base64_data_url("data:image/png,hi"), None);
    assert_eq!(decode_base64_data_url("https://example.com/a.png"), None);
    assert_eq!(decode_base64_data_url("data:image/png;base64,***"), None);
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
        tracker.take_new_images(&first),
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
        tracker.take_new_images(&second),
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
    assert_eq!(tracker.take_new_images(&before).len(), 1);
    let after = vec![tool_output_with_images(
        Some("ctco_1"),
        "call-1",
        &[b"final render"],
    )];
    assert_eq!(
        tracker
            .take_new_images(&after)
            .into_iter()
            .map(|image| image.sha256)
            .collect::<Vec<_>>(),
        vec![hex_sha256(b"final render")]
    );
}
