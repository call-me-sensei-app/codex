//! Gemini thought signatures carried through Codex history.
//!
//! Gemini attaches an opaque `thoughtSignature` to some parts of a model response (the first
//! function call of each step, and usually the last part of a reply). On a stateless
//! `generateContent` request the client must send each signature back on the same part, or the
//! next function-calling request in that turn is rejected.
//!
//! Codex history has no slot for a per-part provider token that survives every request filter, but
//! a `reasoning` item's `encrypted_content` does: it is the one opaque field Codex keeps for every
//! provider. The wire therefore records each signature as a reasoning item placed next to the item
//! that owns the part, and says which neighbour that is.

/// Prefix of a reasoning item's `encrypted_content` that holds a Gemini thought signature.
const PREFIX: &str = "gemini-thought-signature:v1:";

/// Which neighbouring history item owns the signed part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Binding {
    /// The next model part (a function call, or the first part of the next model message).
    Next,
    /// The last model part produced before this item (the end of a streamed reply).
    Previous,
}

impl Binding {
    fn as_str(self) -> &'static str {
        match self {
            Self::Next => "next",
            Self::Previous => "previous",
        }
    }
}

/// Encodes `signature` for a reasoning item's `encrypted_content`.
pub(crate) fn encode(signature: &str, binding: Binding) -> String {
    format!("{PREFIX}{}:{signature}", binding.as_str())
}

/// Decodes a reasoning item's `encrypted_content`, or `None` when it is not a Gemini signature
/// (for example an encrypted reasoning blob from another provider earlier in the thread).
pub(crate) fn decode(encrypted_content: &str) -> Option<(Binding, &str)> {
    let rest = encrypted_content.strip_prefix(PREFIX)?;
    let (binding, signature) = rest.split_once(':')?;
    let binding = match binding {
        "next" => Binding::Next,
        "previous" => Binding::Previous,
        _ => return None,
    };
    (!signature.is_empty()).then_some((binding, signature))
}

/// Google's documented placeholder for a function call that has no signature of its own (a call
/// written by another model earlier in the thread, or history from before this wire recorded
/// signatures). Gemini skips signature validation for such a part instead of rejecting the request.
pub(crate) const SKIP_VALIDATION_SIGNATURE: &str = "skip_thought_signature_validator";

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn round_trips_both_bindings() {
        for binding in [Binding::Next, Binding::Previous] {
            let encoded = encode("Q2lB+/x==", binding);
            assert_eq!(decode(&encoded), Some((binding, "Q2lB+/x==")));
        }
    }

    #[test]
    fn ignores_other_providers_reasoning_blobs() {
        assert_eq!(decode("gAAAAABo-encrypted-openai-reasoning"), None);
        assert_eq!(decode("gemini-thought-signature:v1:sideways:abc"), None);
        assert_eq!(decode("gemini-thought-signature:v1:next:"), None);
    }
}
