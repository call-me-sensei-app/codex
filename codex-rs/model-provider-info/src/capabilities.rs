//! Serializable capability overrides for custom Responses-compatible providers.
//!
//! Unspecified capabilities inherit the provider's existing defaults. Model and
//! turn settings may further restrict the capabilities declared here.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

/// Overrides for the optional API features supported by a custom provider.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ModelProviderCapabilities {
    /// Whether hosted web search may access the live web.
    pub external_web_access: Option<bool>,
    /// Remote context-compaction protocol; omission preserves provider defaults.
    pub remote_compaction: Option<RemoteCompactionSupport>,
    /// Request-body compression the provider's endpoint decodes; omission preserves provider defaults.
    pub request_compression: Option<RequestCompressionSupport>,
    /// Whether the endpoint accepts Responses `prompt_cache_options.comparison_response_id` and
    /// returns `prompt_cache_diagnostics`; omission preserves provider defaults.
    pub prompt_cache_diagnostics: Option<bool>,
    /// Lifetime of an explicit Responses cache breakpoint at the end of the static opening (the
    /// leading `additional_tools` and developer messages; `prompt_cache_breakpoint.ttl`, GPT-5.6+).
    /// Omission sends no explicit breakpoint. Never used with Codex-backend (ChatGPT plan) auth.
    pub prompt_cache_static_ttl: Option<PromptCacheTtl>,
}

/// Responses prompt-cache lifetimes (OpenAI GPT-5.6+): the 30-minute default and the 12-hour
/// minimum, whose writes cost 1.25x and 2.5x input; reads cost the same.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, JsonSchema)]
pub enum PromptCacheTtl {
    #[serde(rename = "30m")]
    ThirtyMinutes,
    #[serde(rename = "12h")]
    TwelveHours,
}

impl PromptCacheTtl {
    /// The wire value (`"30m"` or `"12h"`).
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::ThirtyMinutes => "30m",
            Self::TwelveHours => "12h",
        }
    }
}

/// Remote context-compaction protocols supported by a model provider.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RemoteCompactionSupport {
    /// Use local compaction instead of a provider compaction protocol.
    Unsupported,
    /// Send `compaction_trigger` items over the Responses endpoint.
    V2,
}

/// Request-body encodings a model provider's endpoint decodes.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RequestCompressionSupport {
    /// Send request bodies uncompressed.
    Unsupported,
    /// Send Responses request bodies zstd-compressed (`Content-Encoding: zstd`).
    Zstd,
}
