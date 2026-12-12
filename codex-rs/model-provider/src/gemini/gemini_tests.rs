use super::*;
use crate::create_model_provider;
use codex_login::CodexAuth;
use codex_model_provider_info::WireApi;
use codex_protocol::openai_models::ReasoningEffort;
use codex_utils_redacted_string::RedactedString;
use pretty_assertions::assert_eq;
use std::collections::HashMap;
use std::time::Duration;

fn gemini_info() -> ModelProviderInfo {
    ModelProviderInfo {
        name: "Gemini API".to_string(),
        base_url: None,
        wire_api: WireApi::Gemini,
        ..Default::default()
    }
}

/// A personal key as Angelo sends it, a header; the static value keeps the test off the environment.
fn personal_info(key: &str) -> ModelProviderInfo {
    ModelProviderInfo {
        http_headers: Some(HashMap::from([(
            GEMINI_API_KEY_HEADER.to_string(),
            RedactedString::from(key),
        )])),
        ..gemini_info()
    }
}

#[tokio::test]
async fn a_personal_key_travels_as_its_header_and_never_as_the_openai_login() {
    let provider = create_model_provider(
        personal_info("fake-gemini-key"),
        Some(AuthManager::from_auth_for_testing(CodexAuth::from_api_key(
            "openai-key-must-not-be-used",
        ))),
    );

    assert!(provider.auth_manager().is_none(), "never the host's login");
    assert_eq!(
        provider.account_state(),
        Ok(ProviderAccountState {
            account: Some(ProviderAccount::ApiKey),
            requires_openai_auth: false,
        })
    );
    let auth_headers = provider
        .api_auth()
        .await
        .expect("auth resolves")
        .to_auth_headers()
        .expect("headers");
    assert!(auth_headers.is_empty(), "{auth_headers:?}");

    let api = provider.api_provider().await.expect("api provider");
    let key = api
        .headers
        .get(GEMINI_API_KEY_HEADER)
        .expect("the key header is configured");
    assert_eq!(key.as_bytes(), b"fake-gemini-key");
    assert!(key.is_sensitive(), "the key is redacted from debug output");
    assert_eq!(api.base_url, DEFAULT_GEMINI_BASE_URL);
    assert_eq!(
        api.retry.max_attempts, 0,
        "the wire does not retry by default"
    );
    assert_eq!(api.stream_idle_timeout, Duration::from_secs(15 * 60));
    assert_eq!(
        provider.runtime_base_url().await.expect("base url"),
        Some(DEFAULT_GEMINI_BASE_URL.to_string())
    );
    assert!(!provider.capabilities().web_search);
    assert_eq!(
        provider.capabilities().remote_compaction,
        RemoteCompactionSupport::Unsupported
    );
}

#[tokio::test]
async fn a_gateway_route_uses_bearer_auth_and_its_own_settings() {
    let provider = create_model_provider(
        ModelProviderInfo {
            base_url: Some("https://gateway.example/v1/google/v1beta".to_string()),
            experimental_bearer_token: Some(RedactedString::from("grant-key")),
            stream_idle_timeout_ms: Some(60_000),
            request_max_retries: Some(1),
            ..gemini_info()
        },
        /*auth_manager*/ None,
    );
    let auth_headers = provider
        .api_auth()
        .await
        .expect("auth resolves")
        .to_auth_headers()
        .expect("headers");
    assert_eq!(
        auth_headers
            .get(http::header::AUTHORIZATION)
            .map(http::HeaderValue::as_bytes),
        Some(b"Bearer grant-key".as_slice())
    );
    let api = provider.api_provider().await.expect("api provider");
    assert!(api.headers.get(GEMINI_API_KEY_HEADER).is_none());
    assert_eq!(api.base_url, "https://gateway.example/v1/google/v1beta");
    assert_eq!(api.stream_idle_timeout, Duration::from_secs(60));
    assert_eq!(api.retry.max_attempts, 1);
}

#[test]
fn the_catalog_lists_carbon_at_medium_effort() {
    if let Err(err) = parse_gemini_catalog() {
        panic!("models.json does not parse: {err}");
    }
    let catalog = gemini_models_response();
    let slugs: Vec<&str> = catalog
        .models
        .iter()
        .map(|model| model.slug.as_str())
        .collect();
    assert_eq!(slugs, vec!["gemini-4-carbon"]);
    let carbon = &catalog.models[0];
    assert_eq!(carbon.display_name, "Gemini 4 Carbon");
    assert_eq!(
        carbon.default_reasoning_level,
        Some(ReasoningEffort::Medium)
    );
    assert_eq!(
        carbon
            .supported_reasoning_levels
            .iter()
            .map(|level| level.effort.clone())
            .collect::<Vec<_>>(),
        vec![
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High
        ]
    );
    assert_eq!(carbon.context_window, Some(1_048_576));
    assert!(!carbon.use_responses_lite);
    assert!(
        carbon
            .model_messages
            .as_ref()
            .and_then(|messages| messages.instructions_template.as_deref())
            .is_some_and(|template| !template.is_empty())
    );
}
