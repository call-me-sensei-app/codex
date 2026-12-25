use super::*;
use pretty_assertions::assert_eq;

const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

#[test]
fn a_data_url_is_identified_by_its_bytes() {
    let bytes = BASE64_STANDARD.decode(PNG_1X1).expect("valid base64");
    let url = format!("data:image/png;base64,{PNG_1X1}");
    assert_eq!(data_url_sha256(&url), Some(sha256(&bytes)));
    // The same bytes under another MIME type or letter case are the same picture.
    assert_eq!(
        data_url_sha256(&format!("DATA:image/x-png;charset=binary;BASE64,{PNG_1X1}")),
        Some(sha256(&bytes))
    );
    assert_eq!(
        image_reference_sha256(&ImageReference::Inline {
            image_url: url.into(),
        }),
        sha256(&bytes)
    );
}

#[test]
fn other_references_are_identified_as_written() {
    for url in [
        "https://example.com/a.png".to_string(),
        format!("data:image/png,{PNG_1X1}"),
        "data:image/png;base64,not base64!".to_string(),
    ] {
        assert_eq!(data_url_sha256(&url), None, "{url}");
        assert_eq!(
            image_reference_sha256(&ImageReference::Inline {
                image_url: url.clone().into(),
            }),
            sha256(url.as_bytes()),
            "{url}"
        );
    }
    assert_eq!(
        image_reference_sha256(&ImageReference::File {
            file_id: "file-1".to_string()
        }),
        sha256(b"file-1")
    );
}
