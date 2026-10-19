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
