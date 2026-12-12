//! Proof that an inline image reached the model.
//!
//! A client that hands Codex pictures (a dynamic tool's result, a user attachment) cannot tell on
//! its own whether a picture went into a model request: in code mode the model's script decides
//! whether to forward a tool's picture with `image()`, and a request can fail before the provider
//! consumes it. So the first time the provider shows it consumed a sampling request's input (its
//! first output event, or `response.completed`; never `response.created` alone, which a
//! `response.failed` can still follow), the inline images in that request's input that no earlier
//! consumed request carried are reported in one `ModelInputImages` event, by the SHA-256 of the
//! bytes sent.
//!
//! Codex may re-encode a picture before it reaches history (to fit the prompt-image limits, or to
//! convert a format it does not send as is). The bytes sent then differ from the bytes the client
//! returned, so image preparation records which source bytes each re-encoded picture came from,
//! where it placed it, and the event names both.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::hash::DefaultHasher;
use std::hash::Hasher;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ModelInputImage;
use codex_protocol::protocol::ModelInputImagesEvent;

use crate::client_common::ResponseEvent;
use crate::image_digest::Sha256Digest;
use crate::image_digest::data_url_sha256;
use crate::image_digest::decode_base64_data_url;
use crate::image_digest::sha256;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

/// Whether `event` shows that the provider consumed the request's input. Only model output (an
/// output item, a text, reasoning or tool-call delta) or `response.completed` does:
/// `response.created` and the stream's metadata can still be followed by `response.failed`
/// (for example `context_length_exceeded`), after which the model never processed the input.
/// The match is exhaustive so that a new event kind needs a decision here.
pub(crate) fn event_shows_input_consumed(event: &ResponseEvent) -> bool {
    match event {
        ResponseEvent::OutputItemAdded(_)
        | ResponseEvent::OutputItemDone(_)
        | ResponseEvent::OutputTextDelta(_)
        | ResponseEvent::ToolCallInputDelta { .. }
        | ResponseEvent::ReasoningSummaryDelta { .. }
        | ResponseEvent::ReasoningSummaryDone { .. }
        | ResponseEvent::ReasoningContentDelta { .. }
        | ResponseEvent::ReasoningSummaryPartAdded { .. }
        | ResponseEvent::Completed { .. } => true,
        ResponseEvent::Created { .. }
        | ResponseEvent::GuardianAssessment(_)
        | ResponseEvent::SafetyBuffering(_)
        | ResponseEvent::ServerModel(_)
        | ResponseEvent::ModelVerifications(_)
        | ResponseEvent::TurnModerationMetadata(_)
        | ResponseEvent::ServerReasoningIncluded(_)
        | ResponseEvent::RateLimits(_)
        | ResponseEvent::ModelsEtag(_) => false,
    }
}

/// Re-encoded pictures whose source is remembered, per table. Far more than one session prepares
/// between the preparation of a picture and its first consumed request.
const MAX_PREPARED_SOURCES: usize = 4096;

/// Sources of re-encoded pictures. The prepared-to-source mapping is a fact about content, but two
/// different sources can re-encode to the same bytes (same pixels, different metadata), so a
/// source is looked up first by where the picture was placed and only then by its prepared bytes
/// alone, and an ambiguous answer is never given.
static PREPARED_SOURCES: LazyLock<Mutex<PreparedSources>> =
    LazyLock::new(|| Mutex::new(PreparedSources::default()));

/// Where image preparation put a picture: the thread, the item that carries it (the call ID of a
/// tool output, else the item ID; empty for neither, see [`image_carrier`]) and its position in
/// that item's content.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ImagePlacement<'a> {
    pub(crate) thread_id: &'a str,
    pub(crate) carrier: &'a str,
    pub(crate) content_index: usize,
}

/// The carrier that names an image's item: the call ID of a tool output, else the item ID, else
/// empty. Image preparation and the report key pictures alike through this function.
pub(crate) fn image_carrier<'a>(item_id: Option<&'a str>, call_id: Option<&'a str>) -> &'a str {
    non_empty(call_id)
        .or(non_empty(item_id))
        .unwrap_or_default()
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct PlacementKey {
    thread_id: String,
    carrier: String,
    content_index: usize,
    prepared: Sha256Digest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KnownSource {
    One(Sha256Digest),
    /// Two different sources were recorded for the same key: no answer.
    Ambiguous,
}

impl KnownSource {
    fn with(self, source: Sha256Digest) -> Self {
        match self {
            KnownSource::One(known) if known == source => self,
            KnownSource::One(_) | KnownSource::Ambiguous => KnownSource::Ambiguous,
        }
    }

    fn source(self) -> Option<Sha256Digest> {
        match self {
            KnownSource::One(source) => Some(source),
            KnownSource::Ambiguous => None,
        }
    }
}

/// A map bounded to [`MAX_PREPARED_SOURCES`] keys, forgetting the oldest.
struct BoundedSources<K> {
    sources: HashMap<K, KnownSource>,
    order: VecDeque<K>,
}

impl<K> Default for BoundedSources<K> {
    fn default() -> Self {
        Self {
            sources: HashMap::new(),
            order: VecDeque::new(),
        }
    }
}

impl<K: Clone + Eq + std::hash::Hash> BoundedSources<K> {
    fn insert(&mut self, key: K, source: Sha256Digest) {
        match self.sources.get_mut(&key) {
            Some(known) => *known = known.with(source),
            None => {
                self.sources.insert(key.clone(), KnownSource::One(source));
                self.order.push_back(key);
            }
        }
        while self.order.len() > MAX_PREPARED_SOURCES {
            if let Some(oldest) = self.order.pop_front() {
                self.sources.remove(&oldest);
            }
        }
    }

    fn get(&self, key: &K) -> Option<KnownSource> {
        self.sources.get(key).copied()
    }
}

#[derive(Default)]
struct PreparedSources {
    by_placement: BoundedSources<PlacementKey>,
    by_prepared: BoundedSources<Sha256Digest>,
}

impl PreparedSources {
    fn insert(
        &mut self,
        placement: ImagePlacement<'_>,
        prepared: Sha256Digest,
        source: Sha256Digest,
    ) {
        self.by_placement
            .insert(placement_key(placement, prepared), source);
        self.by_prepared.insert(prepared, source);
    }

    /// The source of the prepared picture at `placement`. Where the placement is known its answer
    /// stands (an ambiguous placement gives none); otherwise (the picture was placed elsewhere,
    /// or before the placement was forgotten) the prepared bytes answer when only one source ever
    /// produced them.
    fn source(
        &self,
        placement: ImagePlacement<'_>,
        prepared: &Sha256Digest,
    ) -> Option<Sha256Digest> {
        match self.by_placement.get(&placement_key(placement, *prepared)) {
            Some(known) => known.source(),
            None => self.by_prepared.get(prepared).and_then(KnownSource::source),
        }
    }
}

fn placement_key(placement: ImagePlacement<'_>, prepared: Sha256Digest) -> PlacementKey {
    PlacementKey {
        thread_id: placement.thread_id.to_string(),
        carrier: placement.carrier.to_string(),
        content_index: placement.content_index,
        prepared,
    }
}

/// Records that image preparation turned the picture in `source_data_url` into `sent_bytes`, the
/// exact bytes it placed in the history item at `placement`. Nothing is recorded when the bytes
/// are unchanged or the source is not a base64 data URL.
pub(crate) fn record_prepared_image_source(
    placement: ImagePlacement<'_>,
    source_data_url: &str,
    sent_bytes: &[u8],
) {
    let Some(source_bytes) = decode_base64_data_url(source_data_url) else {
        return;
    };
    if source_bytes == sent_bytes {
        return;
    }
    let prepared = sha256(sent_bytes);
    let source = sha256(&source_bytes);
    PREPARED_SOURCES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(placement, prepared, source);
}

fn prepared_image_source(
    placement: ImagePlacement<'_>,
    prepared: &Sha256Digest,
) -> Option<Sha256Digest> {
    PREPARED_SOURCES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .source(placement, prepared)
}

/// A cheap fingerprint of a data URL for the digest memo: its length and sampled windows
/// spread over it (the first and the last included), or all of it when short. A different
/// picture of the same length differs in its encoded header, compressed data or checksums, which
/// the windows cover; hashing it all would cost what the memo saves.
fn url_fingerprint(image_url: &str) -> u64 {
    const WINDOW: usize = 32;
    const SAMPLES: usize = 32;
    let bytes = image_url.as_bytes();
    let mut hasher = DefaultHasher::new();
    hasher.write_usize(bytes.len());
    if bytes.len() <= WINDOW * (SAMPLES + 1) {
        hasher.write(bytes);
    } else {
        let span = bytes.len() - WINDOW;
        for sample in 0..=SAMPLES {
            let start = span * sample / SAMPLES;
            hasher.write(&bytes[start..start + WINDOW]);
        }
    }
    hasher.finish()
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
    /// history is not decoded and hashed again on every request. The data URL's fingerprint
    /// (its length and sampled bytes, [`url_fingerprint`]) guards against different content at
    /// the same position.
    digests: HashMap<String, Vec<HashedImage>>,
    /// The digests each carrier has delivered.
    reported: HashMap<String, Vec<Sha256Digest>>,
}

struct HashedImage {
    content_index: usize,
    fingerprint: u64,
    /// None for an image that is not a valid base64 data URL; it is never reported.
    digest: Option<Sha256Digest>,
}

impl TrackerState {
    fn known_digest(
        &self,
        carrier: &str,
        image: &InlineImage<'_>,
        fingerprint: u64,
    ) -> Option<Option<Sha256Digest>> {
        self.digests.get(carrier)?.iter().find_map(|hashed| {
            (hashed.content_index == image.content_index && hashed.fingerprint == fingerprint)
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
        non_empty(Some(image_carrier(self.item_id, self.call_id)))
    }
}

/// An inline image of a sampling request, named by the digest of its bytes. Upstream releases a
/// request's prompt once the stream is set up, so these stand in for its images until the provider
/// shows it consumed the input; they hold no image bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RequestImage {
    item_id: Option<String>,
    call_id: Option<String>,
    content_index: usize,
    digest: Sha256Digest,
}

impl ModelInputImageTracker {
    /// The images in `input`, a sampling request's input, that no earlier consumed request
    /// carried. Only images not seen before are decoded and hashed, so a request with no new image
    /// costs a walk over its items and a fingerprint and lookup per image. Nothing is marked
    /// reported: the request may still fail.
    pub(crate) fn request_images(&self, input: &[ResponseItem]) -> Vec<RequestImage> {
        let mut pending = Vec::new();
        {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            for_each_inline_image(input, |image| {
                let fingerprint = url_fingerprint(image.image_url);
                let known = image
                    .carrier()
                    .and_then(|carrier| state.known_digest(carrier, &image, fingerprint));
                match known {
                    Some(None) => {}
                    Some(Some(digest)) => {
                        if !state.was_reported(image.carrier().unwrap_or_default(), &digest) {
                            pending.push((image, fingerprint, Some(Some(digest))));
                        }
                    }
                    None => pending.push((image, fingerprint, None)),
                }
            });
        }
        if pending.is_empty() {
            return Vec::new();
        }

        // Hash outside the lock.
        let pending = pending
            .into_iter()
            .map(|(image, fingerprint, known)| {
                let digest = known.unwrap_or_else(|| data_url_sha256(image.image_url));
                (image, fingerprint, known.is_none(), digest)
            })
            .collect::<Vec<_>>();

        let mut images = Vec::new();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        for (image, fingerprint, newly_hashed, digest) in pending {
            let carrier = image.carrier().unwrap_or_default();
            if newly_hashed && !carrier.is_empty() {
                state
                    .digests
                    .entry(carrier.to_string())
                    .or_default()
                    .push(HashedImage {
                        content_index: image.content_index,
                        fingerprint,
                        digest,
                    });
            }
            if let Some(digest) = digest {
                images.push(RequestImage {
                    item_id: image.item_id.map(str::to_string),
                    call_id: image.call_id.map(str::to_string),
                    content_index: image.content_index,
                    digest,
                });
            }
        }
        images
    }

    /// Marks `images`, the images of a consumed request in thread `thread_id`, reported, and
    /// returns those no earlier consumed request carried.
    pub(crate) fn report_consumed(
        &self,
        thread_id: &str,
        images: Vec<RequestImage>,
    ) -> Vec<ModelInputImage> {
        let mut reported = Vec::new();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        for image in images {
            let carrier = image_carrier(image.item_id.as_deref(), image.call_id.as_deref());
            // A concurrent request may have reported it since the request's snapshot.
            if state.was_reported(carrier, &image.digest) {
                continue;
            }
            state
                .reported
                .entry(carrier.to_string())
                .or_default()
                .push(image.digest);
            reported.push(ModelInputImage {
                sha256: hex(&image.digest),
                source_sha256: prepared_image_source(
                    ImagePlacement {
                        thread_id,
                        carrier,
                        content_index: image.content_index,
                    },
                    &image.digest,
                )
                .map(|source| hex(&source)),
                content_index: u32::try_from(image.content_index).unwrap_or(u32::MAX),
                item_id: image.item_id,
                call_id: image.call_id,
            });
        }
        reported
    }

    #[cfg(test)]
    pub(crate) fn take_new_images(
        &self,
        thread_id: &str,
        input: &[ResponseItem],
    ) -> Vec<ModelInputImage> {
        self.report_consumed(thread_id, self.request_images(input))
    }
}

/// The images of a sampling request to report once its input is consumed
/// ([`report_consumed_request`]). Taken while the request's prompt is alive.
pub(crate) fn request_images(sess: &Session, input: &[ResponseItem]) -> Vec<RequestImage> {
    sess.services
        .thread_extension_data
        .get_or_init(ModelInputImageTracker::default)
        .request_images(input)
}

/// Reports the new images of a sampling request whose input the provider consumed. Called once
/// per request, on its first event for which [`event_shows_input_consumed`] holds.
pub(crate) async fn report_consumed_request(
    sess: &Session,
    turn_context: &TurnContext,
    images: Vec<RequestImage>,
    response_id: Option<String>,
) {
    let tracker = sess
        .services
        .thread_extension_data
        .get_or_init(ModelInputImageTracker::default);
    let images = tracker.report_consumed(&sess.thread_id.to_string(), images);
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
