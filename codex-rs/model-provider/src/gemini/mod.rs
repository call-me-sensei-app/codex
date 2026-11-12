//! Google Gemini provider (Angelo fork): any provider configured with `wire_api = "gemini"`.
//!
//! Requests go to Google's native Gemini API (`codex_api::GeminiClient`). Credentials use Codex's
//! standard provider composition and nothing else: a personal Gemini API key arrives as an
//! `x-goog-api-key` header (`env_http_headers`), a gateway's key as `Authorization: Bearer`
//! (`env_key`, `experimental_bearer_token` or command `auth`). The ChatGPT login is never used,
//! and no OAuth or Gemini CLI credentials are read. The model catalog is the Gemini models this
//! wire is verified with (`models.json`).

use std::path::PathBuf;
use std::sync::Arc;

use codex_api::GEMINI_API_KEY_HEADER;
use codex_api::Provider;
use codex_api::SharedAuthProvider;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_model_provider_info::ModelProviderInfo;
use codex_models_manager::manager::SharedModelsManager;
use codex_models_manager::manager::StaticModelsManager;
use codex_models_manager::model_info::BASE_INSTRUCTIONS;
use codex_protocol::account::ProviderAccount;
use codex_protocol::error::Result;
use codex_protocol::openai_models::ModelMessages;
use codex_protocol::openai_models::ModelsResponse;

use crate::ProviderCapabilities;
use crate::RemoteCompactionSupport;
use crate::auth::auth_manager_for_provider;
use crate::auth::resolve_provider_auth;
use crate::provider::ModelProvider;
use crate::provider::ModelProviderFuture;
use crate::provider::ProviderAccountResult;
use crate::provider::ProviderAccountState;

/// Google's Gemini API endpoint, used when the provider sets no `base_url`.
pub(crate) const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

/// The Gemini model Codex's helper tasks (approval review, memories) use on this provider.
const GEMINI_HELPER_MODEL: &str = "gemini-4-carbon";

/// Runtime provider for Google's Gemini API.
#[derive(Clone, Debug)]
pub(crate) struct GeminiModelProvider {
    info: ModelProviderInfo,
    /// Only the provider's own command auth, never the host's ChatGPT or OpenAI login.
    auth_manager: Option<Arc<AuthManager>>,
}

impl GeminiModelProvider {
    pub(crate) fn new(info: ModelProviderInfo) -> Self {
        let auth_manager = auth_manager_for_provider(/*auth_manager*/ None, &info);
        Self { info, auth_manager }
    }

    async fn auth(&self) -> Option<CodexAuth> {
        match self.auth_manager.as_ref() {
            Some(auth_manager) => auth_manager.auth().await,
            None => None,
        }
    }
}

impl ModelProvider for GeminiModelProvider {
    fn info(&self) -> &ModelProviderInfo {
        &self.info
    }

    fn include_internal_metadata(&self, _provider: &Provider) -> bool {
        false
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            // Thought summaries stream as reasoning summaries (`includeThoughts`).
            reasoning_summaries: true,
            image_generation: false,
            web_search: false,
            external_web_access: false,
            remote_compaction: RemoteCompactionSupport::Unsupported,
        }
    }

    fn approval_review_preferred_model(&self) -> &'static str {
        GEMINI_HELPER_MODEL
    }

    fn memory_extraction_preferred_model(&self) -> &'static str {
        GEMINI_HELPER_MODEL
    }

    fn memory_consolidation_preferred_model(&self) -> &'static str {
        GEMINI_HELPER_MODEL
    }

    fn auth_manager(&self) -> Option<Arc<AuthManager>> {
        self.auth_manager.clone()
    }

    fn auth(&self) -> ModelProviderFuture<'_, Option<CodexAuth>> {
        Box::pin(GeminiModelProvider::auth(self))
    }

    fn account_state(&self) -> ProviderAccountResult {
        Ok(ProviderAccountState {
            account: Some(ProviderAccount::ApiKey),
            requires_openai_auth: false,
        })
    }

    fn api_provider(&self) -> ModelProviderFuture<'_, Result<Provider>> {
        Box::pin(async move {
            let mut info = self.info.clone();
            info.base_url
                .get_or_insert_with(|| DEFAULT_GEMINI_BASE_URL.to_string());
            let mut provider = info.to_api_provider(/*auth_mode*/ None)?;
            // The key header is a credential: keep it out of debug output and logs.
            if let Some(key) = provider.headers.get_mut(GEMINI_API_KEY_HEADER) {
                key.set_sensitive(true);
            }
            Ok(provider)
        })
    }

    fn runtime_base_url(&self) -> ModelProviderFuture<'_, Result<Option<String>>> {
        Box::pin(async move {
            Ok(Some(
                self.info
                    .base_url
                    .clone()
                    .unwrap_or_else(|| DEFAULT_GEMINI_BASE_URL.to_string()),
            ))
        })
    }

    fn api_auth(&self) -> ModelProviderFuture<'_, Result<SharedAuthProvider>> {
        Box::pin(async move {
            let auth = self.auth().await;
            resolve_provider_auth(auth.as_ref(), &self.info)
        })
    }

    fn models_manager(
        &self,
        _codex_home: PathBuf,
        config_model_catalog: Option<ModelsResponse>,
    ) -> SharedModelsManager {
        self.models_manager_without_cache(config_model_catalog)
    }

    fn models_manager_without_cache(
        &self,
        config_model_catalog: Option<ModelsResponse>,
    ) -> SharedModelsManager {
        let origin = if config_model_catalog.is_some() {
            codex_models_manager::ModelOrigin::ExplicitConfig
        } else {
            codex_models_manager::ModelOrigin::Provider
        };
        let catalog = config_model_catalog.unwrap_or_else(gemini_models_response);
        Arc::new(StaticModelsManager::new(
            /*auth_manager*/ None, catalog, origin,
        ))
    }
}

/// The Gemini models this wire ships with, each using Codex's default base instructions unless
/// the host replaces them.
pub(crate) fn gemini_models_response() -> ModelsResponse {
    match parse_gemini_catalog() {
        Ok(response) => response,
        Err(err) => {
            tracing::error!("bundled Gemini model catalog is invalid: {err}");
            ModelsResponse::default()
        }
    }
}

/// `models.json` with Codex's default base instructions as each model's template (the host
/// normally replaces them; a catalog model must name some).
fn parse_gemini_catalog() -> serde_json::Result<ModelsResponse> {
    let mut catalog: serde_json::Value = serde_json::from_str(include_str!("models.json"))?;
    let messages = serde_json::to_value(ModelMessages {
        instructions_template: Some(BASE_INSTRUCTIONS.to_string()),
        ..Default::default()
    })?;
    for model in catalog
        .get_mut("models")
        .and_then(serde_json::Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        if let Some(model) = model.as_object_mut() {
            model
                .entry("model_messages")
                .or_insert_with(|| messages.clone());
        }
    }
    serde_json::from_value(catalog)
}

#[cfg(test)]
#[path = "gemini_tests.rs"]
mod tests;
