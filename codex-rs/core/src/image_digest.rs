//! Content digests of images, so the same picture is recognised however it travels.
//!
//! A picture is identified by the SHA-256 of its bytes when it is a base64 `data:` URL, the only
//! inline form image preparation keeps; any other reference (a remote URL, an uploaded file, a
//! data URL that does not decode) by the SHA-256 of the reference exactly as written. Code mode's
//! delivery of listed tools' images uses these digests to drop a picture already sent this turn;
//! any other report of delivered images should use the same digests, so both name a picture alike.

use std::cell::RefCell;

use aws_lc_rs::digest::SHA256;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_protocol::models::ImageReference;

pub(crate) type Sha256Digest = [u8; 32];

const MAX_RETAINED_SCRATCH_BYTES: usize = 1024 * 1024;

thread_local! {
    static DECODE_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn sha256(bytes: &[u8]) -> Sha256Digest {
    let digest = aws_lc_rs::digest::digest(&SHA256, bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

fn base64_data_url_payload(image_url: &str) -> Option<&str> {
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
    Some(payload)
}

/// The bytes of a base64 `data:` URL; None for any other URL or a payload that does not decode.
pub(crate) fn decode_base64_data_url(image_url: &str) -> Option<Vec<u8>> {
    let payload = base64_data_url_payload(image_url)?;
    BASE64_STANDARD.decode(payload).ok()
}

/// SHA-256 of the bytes of a base64 `data:` URL; None for any other URL.
pub(crate) fn data_url_sha256(image_url: &str) -> Option<Sha256Digest> {
    let payload = base64_data_url_payload(image_url)?;
    DECODE_SCRATCH.with(|cell| {
        let mut buf = cell.borrow_mut();
        buf.clear();
        let res = BASE64_STANDARD
            .decode_vec(payload, &mut buf)
            .ok()
            .map(|()| sha256(&buf));
        buf.clear();
        if buf.capacity() > MAX_RETAINED_SCRATCH_BYTES {
            buf.shrink_to(MAX_RETAINED_SCRATCH_BYTES);
        }
        res
    })
}

/// The digest that identifies `image`: of its bytes for a base64 data URL, else of the reference
/// exactly as written.
pub(crate) fn image_reference_sha256(image: &ImageReference) -> Sha256Digest {
    match image {
        ImageReference::Inline { image_url } => {
            data_url_sha256(image_url).unwrap_or_else(|| sha256(image_url.as_bytes()))
        }
        ImageReference::File { file_id } => sha256(file_id.as_bytes()),
    }
}

#[cfg(test)]
#[path = "image_digest_tests.rs"]
mod tests;
