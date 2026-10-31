//! Proof that an inline image reached the model.
//!
//! A client that hands Codex pictures (a dynamic tool's result, a user attachment) cannot tell on
//! its own whether a picture went into a model request: in code mode the model's script decides
//! whether to forward a tool's picture with `image()`, and a request can fail before the provider
//! accepts it. So the first time a sampling request is accepted (`response.created` or
//! `response.completed`), the inline images in that request's input that no earlier accepted
//! request carried are reported in one `ModelInputImages` event, by the SHA-256 of the bytes sent.
//!
//! Codex may re-encode a picture before it reaches history (to fit the prompt-image limits, or to
//! convert a format it does not send as is). The bytes sent then differ from the bytes the client
//! returned, so image preparation records which source bytes each re-encoded picture came from,
//! and the event names both.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::PoisonError;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ModelInputImage;
use codex_protocol::protocol::ModelInputImagesEvent;
use sha2::Digest;
use sha2::Sha256;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

pub(crate) type Sha256Digest = [u8; 32];

/// Re-encoded pictures whose source is remembered. Far more than one session prepares between
/// the preparation of a picture and its first accepted request; 64 bytes per entry.
const MAX_PREPARED_SOURCES: usize = 4096;

/// Prepared-bytes digest to source-bytes digest, for pictures Codex re-encoded. The mapping is a
/// fact about content, true for every session, so one process-wide table serves them all.
static PREPARED_SOURCES: LazyLock<Mutex<PreparedSources>> =
    LazyLock::new(|| Mutex::new(PreparedSources::default()));

#[derive(Default)]
struct PreparedSources {
    by_prepared: HashMap<Sha256Digest, Sha256Digest>,
    order: VecDeque<Sha256Digest>,
}

impl PreparedSources {
    fn insert(&mut self, prepared: Sha256Digest, source: Sha256Digest) {
        if self.by_prepared.insert(prepared, source).is_none() {
            self.order.push_back(prepared);
        }
        while self.order.len() > MAX_PREPARED_SOURCES {
            if let Some(oldest) = self.order.pop_front() {
                self.by_prepared.remove(&oldest);
            }
        }
    }
}

/// Records that image preparation turned the picture in `source_data_url` into `prepared_bytes`.
/// Nothing is recorded when the bytes are unchanged or the source is not a base64 data URL.
pub(crate) fn record_prepared_image_source(source_data_url: &str, prepared_bytes: &[u8]) {
    let Some(source_bytes) = decode_base64_data_url(source_data_url) else {
        return;
    };
    if source_bytes == prepared_bytes {
        return;
    }
    let prepared = sha256(prepared_bytes);
    let source = sha256(&source_bytes);
    PREPARED_SOURCES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(prepared, source);
}

fn prepared_image_source(prepared: &Sha256Digest) -> Option<Sha256Digest> {
    PREPARED_SOURCES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .by_prepared
        .get(prepared)
        .copied()
}

/// The images each session has reported, so each is reported once. Lives in the session's
/// thread extension data.
///
/// An image is identified by its digest and its carrier: the call ID of the tool output that
/// carries it, else the item ID of the message. The same picture returned by two calls is
/// reported for each; the same picture twice in one output is reported once.
#[derive(Default)]
pub(crate) struct ModelInputImageTracker {
    state: Mutex<TrackerState>,
}

#[derive(Default)]
struct TrackerState {
    /// Digests already computed, by carrier and content position, so an image that stays in
    /// history is not decoded and hashed again on every request. The data URL's length guards
    /// against different content at the same position.
    digests: HashMap<String, Vec<HashedImage>>,
    /// The digests each carrier has delivered.
    reported: HashMap<String, Vec<Sha256Digest>>,
}

struct HashedImage {
    content_index: usize,
    url_len: usize,
    /// None for an image that is not a valid base64 data URL; it is never reported.
    digest: Option<Sha256Digest>,
}

impl TrackerState {
    fn known_digest(&self, carrier: &str, image: &InlineImage<'_>) -> Option<Option<Sha256Digest>> {
        self.digests.get(carrier)?.iter().find_map(|hashed| {
            (hashed.content_index == image.content_index && hashed.url_len == image.image_url.len())
                .then_some(hashed.digest)
        })
    }

    fn was_reported(&self, carrier: &str, digest: &Sha256Digest) -> bool {
        self.reported
            .get(carrier)
            .is_some_and(|digests| digests.contains(digest))
    }
}

struct InlineImage<'a> {
    item_id: Option<&'a str>,
    call_id: Option<&'a str>,
    content_index: usize,
    image_url: &'a str,
}

impl InlineImage<'_> {
    /// The call ID of a tool output, else the item ID of a message; None for an item with
    /// neither.
    fn carrier(&self) -> Option<&str> {
        self.call_id.or(self.item_id)
    }
}

impl ModelInputImageTracker {
    /// The images in `input`, the input of an accepted request, that no earlier accepted request
    /// carried; they are marked reported. Only images not seen before are decoded and hashed, so
    /// a request with no new image costs a walk over its items and a lookup per image.
    pub(crate) fn take_new_images(&self, input: &[ResponseItem]) -> Vec<ModelInputImage> {
        let mut pending = Vec::new();
        {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            for_each_inline_image(input, |image| {
                let known = image
                    .carrier()
                    .and_then(|carrier| state.known_digest(carrier, &image));
                match known {
                    Some(None) => {}
                    Some(Some(digest)) => {
                        if !state.was_reported(image.carrier().unwrap_or_default(), &digest) {
                            pending.push((image, Some(Some(digest))));
                        }
                    }
                    None => pending.push((image, None)),
                }
            });
        }
        if pending.is_empty() {
            return Vec::new();
        }

        // Hash outside the lock.
        let pending = pending
            .into_iter()
            .map(|(image, known)| {
                let digest = known.unwrap_or_else(|| data_url_sha256(image.image_url));
                (image, known.is_none(), digest)
            })
            .collect::<Vec<_>>();

        let mut images = Vec::new();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        for (image, newly_hashed, digest) in pending {
            let carrier = image.carrier().unwrap_or_default();
            if newly_hashed && !carrier.is_empty() {
                state
                    .digests
                    .entry(carrier.to_string())
                    .or_default()
                    .push(HashedImage {
                        content_index: image.content_index,
                        url_len: image.image_url.len(),
                        digest,
                    });
            }
            let Some(digest) = digest else {
                continue;
            };
            // A concurrent request may have reported it since the first pass.
            if state.was_reported(carrier, &digest) {
                continue;
            }
            state
                .reported
                .entry(carrier.to_string())
                .or_default()
                .push(digest);
            images.push(ModelInputImage {
                item_id: image.item_id.map(str::to_string),
                call_id: image.call_id.map(str::to_string),
                content_index: u32::try_from(image.content_index).unwrap_or(u32::MAX),
                sha256: hex(&digest),
                source_sha256: prepared_image_source(&digest).map(|source| hex(&source)),
            });
        }
        images
    }
}

/// Reports the new images of an accepted sampling request. Called once per request, on the
/// first of `response.created` and `response.completed`.
pub(crate) async fn report_accepted_request(
    sess: &Session,
    turn_context: &TurnContext,
    input: &[ResponseItem],
    response_id: Option<String>,
) {
    let tracker = sess
        .services
        .thread_extension_data
        .get_or_init(ModelInputImageTracker::default);
    let images = tracker.take_new_images(input);
    if images.is_empty() {
        return;
    }
    sess.send_event(
        turn_context,
        EventMsg::ModelInputImages(ModelInputImagesEvent {
            response_id,
            images,
        }),
    )
    .await;
}

fn for_each_inline_image<'a>(input: &'a [ResponseItem], mut visit: impl FnMut(InlineImage<'a>)) {
    for item in input {
        match item {
            ResponseItem::Message { id, content, .. } => {
                for (content_index, content) in content.iter().enumerate() {
                    if let ContentItem::InputImage {
                        image: ImageReference::Inline { image_url },
                        ..
                    } = content
                    {
                        visit(InlineImage {
                            item_id: non_empty(id.as_deref()),
                            call_id: None,
                            content_index,
                            image_url,
                        });
                    }
                }
            }
            ResponseItem::FunctionCallOutput {
                id,
                call_id,
                output,
                ..
            } => visit_tool_output(
                non_empty(id.as_deref()),
                non_empty(call_id.as_deref()),
                output,
                &mut visit,
            ),
            ResponseItem::CustomToolCallOutput {
                id,
                call_id,
                output,
                ..
            } => visit_tool_output(
                non_empty(id.as_deref()),
                non_empty(Some(call_id.as_str())),
                output,
                &mut visit,
            ),
            ResponseItem::AdditionalTools { .. }
            | ResponseItem::AgentMessage { .. }
            | ResponseItem::Reasoning { .. }
            | ResponseItem::LocalShellCall { .. }
            | ResponseItem::FunctionCall { .. }
            | ResponseItem::ToolSearchCall { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::ToolSearchOutput { .. }
            | ResponseItem::WebSearchCall { .. }
            | ResponseItem::ImageGenerationCall { .. }
            | ResponseItem::Compaction { .. }
            | ResponseItem::ConfigurationUpdate { .. }
            | ResponseItem::CompactionTrigger { .. }
            | ResponseItem::ContextCompaction { .. }
            | ResponseItem::Other => {}
        }
    }
}

fn visit_tool_output<'a>(
    item_id: Option<&'a str>,
    call_id: Option<&'a str>,
    output: &'a FunctionCallOutputPayload,
    visit: &mut impl FnMut(InlineImage<'a>),
) {
    let Some(content) = output.content_items() else {
        return;
    };
    for (content_index, content) in content.iter().enumerate() {
        if let FunctionCallOutputContentItem::InputImage {
            image: ImageReference::Inline { image_url },
            ..
        } = content
        {
            visit(InlineImage {
                item_id,
                call_id,
                content_index,
                image_url,
            });
        }
    }
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

/// SHA-256 of the bytes of a base64 `data:` URL; None for any other URL.
pub(crate) fn data_url_sha256(image_url: &str) -> Option<Sha256Digest> {
    decode_base64_data_url(image_url).map(|bytes| sha256(&bytes))
}

/// The bytes of a base64 `data:` URL, the only inline form image preparation keeps.
pub(crate) fn decode_base64_data_url(image_url: &str) -> Option<Vec<u8>> {
    let rest = image_url
        .get(.."data:".len())
        .filter(|prefix| prefix.eq_ignore_ascii_case("data:"))
        .and_then(|_| image_url.get("data:".len()..))?;
    let (metadata, payload) = rest.split_once(',')?;
    if !metadata
        .split(';')
        .any(|part| part.eq_ignore_ascii_case("base64"))
    {
        return None;
    }
    BASE64_STANDARD.decode(payload).ok()
}

pub(crate) fn sha256(bytes: &[u8]) -> Sha256Digest {
    Sha256::digest(bytes).into()
}

/// Lowercase hex, as the event reports digests.
pub(crate) fn hex(digest: &Sha256Digest) -> String {
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
#[path = "model_input_images_tests.rs"]
mod tests;
