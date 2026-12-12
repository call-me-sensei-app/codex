//! The images a listed dynamic tool returns to an `exec` cell always reach the model.
//!
//! A nested tool's result reaches the script as one string, its text and image data URLs joined
//! by "\n", and only a script that calls `image()` puts a picture in the model's input. Scripts
//! lose pictures: `imgs.forEach(image)` throws on the index argument, `text(view)` sends the data
//! URL as text, and some scripts read only the JSON. For the dynamic tools a client lists in the
//! config's `code_mode_forward_dynamic_tool_images`, core keeps each result's images per cell when
//! the call completes, before the script sees the result, and appends them to the cell's next
//! `exec` or `wait` response, before truncation (which keeps images).
//!
//! Each turn remembers the digests (`image_digest`) of the listed tools' images it has delivered,
//! whether the script forwarded them or core appended them, and the detail each was delivered at.
//! An image is appended only when the turn has not delivered it, and a later `image()` of a
//! delivered one is dropped unless it asks for a higher detail than the model got, so the model
//! gets each picture once: a script that forwards in the same response is unchanged byte for
//! byte, and one that forwards after a yield or from another cell (`store()`/`load()`) finds the
//! picture already delivered on the earlier response. A script's `image()` of a picture any cell
//! still keeps delivers it, and that cell's copy is dropped.
//!
//! A script's image counts as the delivery only when image preparation keeps it (an image
//! preparation replaces with a placeholder, such as detail `low` where the model refuses it, was
//! never seen by the model), and an appended copy whose detail preparation would refuse is sent at
//! the default detail. The record of deliveries lasts while the session's history does: when
//! history is rewritten (compaction, rollback), the images it held may be gone, so the record
//! starts over and a later `image()` reaches the model again.
//!
//! A delivered picture's data URL in the script's text becomes `[image delivered]`; nothing else
//! in the text changes. Images that did not come from a listed tool are never touched, and nothing
//! is touched for a model without image input.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_analytics::ImageDetailSetting;
use codex_code_mode::CellId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::DEFAULT_IMAGE_DETAIL;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseInputItem;

use crate::image_digest::Sha256Digest;
use crate::image_digest::data_url_sha256;
use crate::image_digest::image_reference_sha256;
use crate::image_preparation::ImagePreparationMode;
use crate::image_preparation::prepared_image_detail;
use crate::original_image_detail::sanitized_original_image_detail;

/// Cells whose undelivered images are kept at once; the oldest is dropped first.
const MAX_REMEMBERED_CELLS: usize = 32;

/// Stands in, in the script's text, for the data URL of an image the turn delivered.
pub(crate) const DELIVERED_IMAGE_PLACEHOLDER: &str = "[image delivered]";

/// Longest `data:` URL metadata (MIME type and parameters) looked at in text.
const MAX_DATA_URL_METADATA: usize = 256;

/// How the model will receive a response's images: the detail sanitizing and image preparation
/// that follow delivery give each one, or whether preparation refuses it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ImageAcceptance {
    pub(crate) mode: ImagePreparationMode,
    pub(crate) supports_original_detail: bool,
}

/// The detail the model gets an image at, ordered: a higher one shows more.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum DeliveredDetail {
    /// Passed through without preparation (a file ID or a non-data URL).
    AsSent,
    High,
    Original,
}

impl ImageAcceptance {
    /// None when image preparation replaces the image with a placeholder.
    fn delivered_detail(
        self,
        image: &ImageReference,
        detail: Option<ImageDetail>,
    ) -> Option<DeliveredDetail> {
        let detail = sanitized_original_image_detail(self.supports_original_detail, detail);
        match prepared_image_detail(image, detail, self.mode) {
            Ok(None) => Some(DeliveredDetail::AsSent),
            Ok(Some(ImageDetailSetting::High)) => Some(DeliveredDetail::High),
            Ok(Some(ImageDetailSetting::Original)) => Some(DeliveredDetail::Original),
            Err(_) => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct ToolImage {
    /// Always an `InputImage`, with a detail.
    item: FunctionCallOutputContentItem,
    digest: Sha256Digest,
}

#[derive(Default)]
pub(crate) struct ToolImages {
    cells: Mutex<VecDeque<(CellId, Vec<ToolImage>)>>,
    turn: Mutex<TurnDeliveries>,
}

#[derive(Default)]
struct TurnDeliveries {
    turn_id: String,
    /// The session history's version the record belongs to.
    history_version: u64,
    /// The listed tools' images in the model's input this turn, by digest, and the detail of the
    /// most detailed copy.
    delivered: HashMap<Sha256Digest, DeliveredDetail>,
}

/// The response a cell's taken images are for.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DeliveryContext<'a> {
    pub(crate) turn_id: &'a str,
    pub(crate) history_version: u64,
    pub(crate) acceptance: ImageAcceptance,
}

/// A cell's images taken for one response, applied to its content items.
pub(crate) struct ToolImageDelivery<'a> {
    store: &'a ToolImages,
    context: DeliveryContext<'a>,
    images: Vec<ToolImage>,
}

impl ToolImageDelivery<'_> {
    pub(super) fn apply(self, items: &mut Vec<FunctionCallOutputContentItem>) {
        self.store.deliver(self.context, items, self.images);
    }
}

impl ToolImages {
    /// Keeps the images in a listed tool's result until the cell's next response.
    pub(super) fn capture(&self, cell_id: &CellId, result: ResponseInputItem) {
        let images = images_in_result(result)
            .into_iter()
            .map(|(image, detail)| ToolImage {
                digest: image_reference_sha256(&image),
                item: FunctionCallOutputContentItem::InputImage {
                    image,
                    detail: detail.or(Some(DEFAULT_IMAGE_DETAIL)),
                },
            })
            .collect::<Vec<_>>();
        if images.is_empty() {
            return;
        }
        let mut cells = self.cells.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, kept)) = cells.iter_mut().find(|(id, _)| id == cell_id) {
            kept.extend(images);
            return;
        }
        if cells.len() >= MAX_REMEMBERED_CELLS {
            cells.pop_front();
        }
        cells.push_back((cell_id.clone(), images));
    }

    /// The cell's images captured since its last response, for the response about to be sent.
    pub(super) fn take<'a>(
        &'a self,
        cell_id: &CellId,
        context: DeliveryContext<'a>,
    ) -> ToolImageDelivery<'a> {
        let images = {
            let mut cells = self.cells.lock().unwrap_or_else(PoisonError::into_inner);
            cells
                .iter()
                .position(|(id, _)| id == cell_id)
                .and_then(|index| cells.remove(index))
                .map(|(_, images)| images)
                .unwrap_or_default()
        };
        ToolImageDelivery {
            store: self,
            context,
            images,
        }
    }

    pub(super) fn forget(&self, cell_id: &CellId) {
        self.cells
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(id, _)| id != cell_id);
    }

    /// Drops every kept copy of the given pictures, whichever cell keeps them.
    fn drop_kept(&self, digests: &HashSet<Sha256Digest>) {
        if digests.is_empty() {
            return;
        }
        let mut cells = self.cells.lock().unwrap_or_else(PoisonError::into_inner);
        for (_, kept) in cells.iter_mut() {
            kept.retain(|image| !digests.contains(&image.digest));
        }
        cells.retain(|(_, kept)| !kept.is_empty());
    }

    /// Whether any cell keeps a picture with this digest.
    fn is_kept(&self, digest: &Sha256Digest) -> bool {
        self.cells
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|(_, kept)| kept.iter().any(|image| &image.digest == digest))
    }

    fn deliver(
        &self,
        context: DeliveryContext<'_>,
        items: &mut Vec<FunctionCallOutputContentItem>,
        images: Vec<ToolImage>,
    ) {
        let mut turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner);
        if turn.turn_id != context.turn_id || turn.history_version != context.history_version {
            turn.turn_id = context.turn_id.to_string();
            turn.history_version = context.history_version;
            turn.delivered.clear();
        }
        let captured = images
            .iter()
            .map(|image| image.digest)
            .collect::<HashSet<_>>();
        if captured.is_empty() && turn.delivered.is_empty() && !self.keeps_any() {
            // No listed tool's image in this turn: the response stays exactly as it was.
            return;
        }

        // The script's own image() items: the first copy the model will see of a listed tool's
        // image delivers it, a repeat at no higher detail is dropped, and any other image (one
        // preparation refuses, or not from a listed tool) is left alone.
        let mut delivered_by_script = HashSet::new();
        items.retain(|item| {
            let FunctionCallOutputContentItem::InputImage { image, detail } = item else {
                return true;
            };
            let Some(delivered_detail) = context.acceptance.delivered_detail(image, *detail) else {
                return true;
            };
            let digest = image_reference_sha256(image);
            match turn.delivered.get(&digest) {
                Some(earlier) if *earlier >= delivered_detail => false,
                Some(_) => {
                    turn.delivered.insert(digest, delivered_detail);
                    true
                }
                None => {
                    if captured.contains(&digest) || self.is_kept(&digest) {
                        turn.delivered.insert(digest, delivered_detail);
                        delivered_by_script.insert(digest);
                    }
                    true
                }
            }
        });
        // Any other cell's copy of a picture the script delivered must not arrive again.
        self.drop_kept(&delivered_by_script);

        for image in images {
            if turn.delivered.contains_key(&image.digest) {
                continue;
            }
            let ToolImage { mut item, digest } = image;
            let FunctionCallOutputContentItem::InputImage { image, detail } = &mut item else {
                continue;
            };
            let delivered_detail = match context.acceptance.delivered_detail(image, *detail) {
                Some(delivered_detail) => delivered_detail,
                None => {
                    // The tool's detail would make preparation drop the picture: send it at the
                    // default, which preparation keeps for any image it can decode.
                    *detail = Some(DEFAULT_IMAGE_DETAIL);
                    match context.acceptance.delivered_detail(image, *detail) {
                        Some(delivered_detail) => delivered_detail,
                        // Refused for its reference alone (a remote URL): every copy would be.
                        None => continue,
                    }
                }
            };
            turn.delivered.insert(digest, delivered_detail);
            items.push(item);
        }

        if turn.delivered.is_empty() {
            return;
        }
        for item in items.iter_mut() {
            if let FunctionCallOutputContentItem::InputText { text } = item
                && let Some(replaced) =
                    replace_delivered_data_urls(text, |digest| turn.delivered.contains_key(digest))
            {
                *text = replaced;
            }
        }
    }

    fn keeps_any(&self) -> bool {
        self.cells
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|(_, kept)| !kept.is_empty())
    }
}

/// The images in a tool's result, as the model would get them from a direct call.
fn images_in_result(
    result: ResponseInputItem,
) -> Vec<(ImageReference, Option<codex_protocol::models::ImageDetail>)> {
    match result {
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => match output.body {
            FunctionCallOutputBody::ContentItems(items) => items
                .into_iter()
                .filter_map(|item| match item {
                    FunctionCallOutputContentItem::InputImage { image, detail } => {
                        Some((image, detail))
                    }
                    FunctionCallOutputContentItem::InputText { .. }
                    | FunctionCallOutputContentItem::InputAudio { .. }
                    | FunctionCallOutputContentItem::EncryptedContent { .. } => None,
                })
                .collect(),
            FunctionCallOutputBody::Text(_) => Vec::new(),
        },
        ResponseInputItem::Message { content, .. } => content
            .into_iter()
            .filter_map(|item| match item {
                ContentItem::InputImage { image, detail } => Some((image, detail)),
                ContentItem::InputText { .. }
                | ContentItem::OutputText { .. }
                | ContentItem::InputAudio { .. } => None,
            })
            .collect(),
        ResponseInputItem::ToolSearchOutput { .. }
        | ResponseInputItem::McpToolCallOutput { .. } => Vec::new(),
    }
}

/// `text` with the base64 data URL of every delivered image (`is_delivered`) replaced by the
/// placeholder, or None when it has none. A data URL is replaced only when its bytes hash to a
/// delivered image, so the rest of the text, and any other data URL, is kept byte for byte.
pub(super) fn replace_delivered_data_urls(
    text: &str,
    is_delivered: impl Fn(&Sha256Digest) -> bool,
) -> Option<String> {
    if !text.contains("data:") {
        return None;
    }
    let mut replaced = String::new();
    let mut copied = 0;
    let mut search = 0;
    while let Some(found) = text[search..].find("data:") {
        let start = search + found;
        let Some(len) = data_url_len(&text[start..]) else {
            search = start + "data:".len();
            continue;
        };
        let end = start + len;
        if data_url_sha256(&text[start..end]).is_some_and(|digest| is_delivered(&digest)) {
            replaced.push_str(&text[copied..start]);
            replaced.push_str(DELIVERED_IMAGE_PLACEHOLDER);
            copied = end;
        }
        search = end;
    }
    (copied > 0).then(|| {
        replaced.push_str(&text[copied..]);
        replaced
    })
}

/// Length of the base64 data URL that starts `text` (`data:`, metadata without spaces or quotes,
/// a comma, then the longest run of base64 characters), or None.
fn data_url_len(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let comma = bytes
        .iter()
        .take("data:".len() + MAX_DATA_URL_METADATA)
        .position(|byte| *byte == b',')?;
    if bytes["data:".len()..comma]
        .iter()
        .any(|byte| byte.is_ascii_whitespace() || matches!(byte, b'"' | b'\'' | b'\\'))
    {
        return None;
    }
    let payload = bytes[comma + 1..]
        .iter()
        .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
        .count();
    (payload > 0).then_some(comma + 1 + payload)
}

#[cfg(test)]
#[path = "tool_images_tests.rs"]
mod tests;
