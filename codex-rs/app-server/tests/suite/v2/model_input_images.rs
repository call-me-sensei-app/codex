//! `turn/modelInputImages` reaches a v2 client: once the provider accepts a request carrying an
//! inline image, the client is told the image's SHA-256, once.

use anyhow::Context;
use anyhow::Result;
use app_test_support::MockResponsesConfig;
use app_test_support::TestAppServer;
use app_test_support::create_final_assistant_message_sse_response;
use app_test_support::create_mock_responses_server_sequence_unchecked;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ImageReference as V2ImageReference;
use codex_app_server_protocol::ModelInputImage;
use codex_app_server_protocol::ModelInputImagesNotification;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::UserInput as V2UserInput;
use pretty_assertions::assert_eq;
use sha2::Digest;
use sha2::Sha256;
use tempfile::TempDir;
use tokio::time::timeout;

#[cfg(windows)]
const DEFAULT_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25);
#[cfg(not(windows))]
const DEFAULT_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A 1x1 PNG, within every prompt-image limit, so it reaches the model unchanged.
const TINY_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

#[tokio::test]
async fn model_input_images_notification_reaches_a_v2_client() -> Result<()> {
    let responses = vec![create_final_assistant_message_sse_response("Done")?];
    let server = create_mock_responses_server_sequence_unchecked(responses).await;
    let codex_home = TempDir::new()?;
    MockResponsesConfig::new(&server.uri()).write(codex_home.path())?;
    let mut mcp = TestAppServer::builder()
        .with_codex_home(codex_home.path())
        .build_initialized()
        .await?;

    let ThreadStartResponse { thread, .. } = mcp
        .start_thread(ThreadStartParams {
            model: Some("mock-model".to_string()),
            ..Default::default()
        })
        .await?;
    let TurnStartResponse { turn } = mcp
        .request(|request_id| ClientRequest::TurnStart {
            request_id,
            params: TurnStartParams {
                thread_id: thread.id.clone(),
                input: vec![
                    V2UserInput::Text {
                        text: "Describe this image".to_string(),
                        text_elements: Vec::new(),
                    },
                    V2UserInput::Image {
                        image: V2ImageReference::Inline {
                            url: format!("data:image/png;base64,{TINY_PNG_BASE64}").into(),
                        },
                        detail: None,
                    },
                ],
                ..Default::default()
            },
        })
        .await?;

    let mut notifications = Vec::new();
    timeout(DEFAULT_READ_TIMEOUT, async {
        loop {
            let notification = mcp
                .read_stream_until_matching_notification(
                    "model input images or turn completion",
                    |notification| {
                        matches!(
                            notification.method.as_str(),
                            "turn/modelInputImages" | "turn/completed"
                        )
                    },
                )
                .await?;
            if notification.method == "turn/completed" {
                return Ok::<(), anyhow::Error>(());
            }
            let params = notification
                .params
                .context("turn/modelInputImages params")?;
            notifications.push(serde_json::from_value::<ModelInputImagesNotification>(
                params,
            )?);
        }
    })
    .await??;

    let png = BASE64_STANDARD.decode(TINY_PNG_BASE64)?;
    let sha256: String = Sha256::digest(&png)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let [notification] = notifications.as_slice() else {
        panic!("expected one turn/modelInputImages notification: {notifications:?}");
    };
    let [image] = notification.images.as_slice() else {
        panic!("expected one image: {notification:?}");
    };
    assert!(
        image
            .item_id
            .as_deref()
            .is_some_and(|id| id.starts_with("msg_")),
        "{image:?}"
    );
    assert_eq!(
        notification,
        &ModelInputImagesNotification {
            thread_id: thread.id,
            turn_id: turn.id,
            response_id: Some("resp-1".to_string()),
            images: vec![ModelInputImage {
                item_id: image.item_id.clone(),
                call_id: None,
                content_index: image.content_index,
                sha256,
                source_sha256: None,
            }],
        }
    );
    Ok(())
}
