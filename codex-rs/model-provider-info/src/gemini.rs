//! Angelo fork: provider rules of the native Gemini wire (`wire_api = "gemini"`, see
//! `codex-api/src/gemini`). Kept out of `lib.rs` so upstream rebases touch only a few lines.

use crate::ModelProviderInfo;
use crate::WireApi;

// A Gemini thinking model can be silent for minutes before its first byte, and Google recommends
// client timeouts of at least 15 minutes. A resend repeats the whole prompt and its thinking, so
// the wire does not retry by default: the host decides whether a failed turn is worth resending.
pub(crate) const STREAM_IDLE_TIMEOUT_MS: u64 = 900_000;
pub(crate) const STREAM_MAX_RETRIES: u64 = 0;
pub(crate) const REQUEST_MAX_RETRIES: u64 = 0;

impl ModelProviderInfo {
    /// The default for this provider's wire: `responses` for the Responses API, `gemini` for
    /// the Gemini wire. An explicit setting always wins over either.
    pub(crate) fn wire_default(&self, responses: u64, gemini: u64) -> u64 {
        match self.wire_api {
            WireApi::Responses => responses,
            WireApi::Gemini => gemini,
        }
    }
}

/// The Gemini wire is HTTP streaming with Codex's standard API-key or bearer credentials only.
pub(crate) fn validate(info: &ModelProviderInfo) -> Result<(), String> {
    let conflicts: Vec<&str> = [
        (info.supports_websockets, "supports_websockets"),
        (info.requires_openai_auth, "requires_openai_auth"),
        (info.aws.is_some(), "aws"),
        (info.gateway_oauth.is_some(), "gateway_oauth"),
    ]
    .into_iter()
    .filter_map(|(conflict, name)| conflict.then_some(name))
    .collect();
    if conflicts.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "provider wire_api = \"gemini\" cannot be combined with {}",
            conflicts.join(", ")
        ))
    }
}
