//! Checks retained providers against managed policy and the current provider selection.

use super::*;
use anyhow::Result;
use codex_config::CloudConfigBundleLoadError;
use codex_config::CloudConfigBundleLoadErrorCode;
use codex_config::ThreadConfigContext;
use codex_config::ThreadConfigLoadError;
use codex_config::ThreadConfigLoadErrorCode;
use codex_config::ThreadConfigLoaderFuture;
use codex_config::ThreadConfigSource;
use codex_config::test_support::CloudConfigBundleFixture;
use pretty_assertions::assert_eq;
use tempfile::tempdir;
use test_case::test_case;

#[test_case(AMAZON_BEDROCK_PROVIDER_ID, "aws.region = 'us-west-2'", "us-west-2", "us-east-1", None; "bedrock")]
#[test_case(AMAZON_BEDROCK_RUNTIME_PROVIDER_ID, "aws.region = 'us-west-2'", "us-west-2", "us-east-1", None; "bedrock_runtime")]
#[test_case(GCP_PROVIDER_ID, "project_id = 'example-project'\nlocation = 'us-central1'", "example-project", "other-project", None; "gcp_project")]
#[test_case(GCP_PROVIDER_ID, "project_id = 'example-project'\nlocation = 'us-central1'", "us-central1", "us-east4", None; "gcp_location")]
#[test_case(GCP_PROVIDER_ID, "project_id = 'example-project'\nauth.command = 'print-token'", "print-token", "other-token", None; "gcp_auth")]
#[test_case("openai", "model_catalog_url = 'https://chatgpt.com/backend-api/codex/models'", "https://chatgpt.com/backend-api/codex/models", "https://chatgpt.com/backend-api/codex/other-models", None; "openai_catalog")]
#[test_case("openai", "model_catalog_url = 'https://chatgpt.com/backend-api/codex/models'", "https://chatgpt.com/backend-api/codex/models", "https://chatgpt.com/backend-api/codex/other-models", Some("https://us.api.openai.com/v1"); "openai_regional_catalog")]
#[tokio::test]
async fn provider_requirements_resolve_builtin_overrides(
    provider_id: &str,
    provider_config: &str,
    original: &str,
    replacement: &str,
    openai_base_url: Option<&str>,
) -> Result<()> {
    let home = tempdir()?;
    let workspace = tempdir()?;
    if let Some(base_url) = openai_base_url {
        std::fs::write(
            home.path().join("config.toml"),
            format!("openai_base_url = '{base_url}'"),
        )?;
    }
    let requirements = format!(
        "model_provider = '{provider_id}'\n[model_providers.{provider_id}]\n{provider_config}"
    );
    let manager = ConfigManager::new_for_tests(
        home.path().to_path_buf(),
        Vec::new(),
        LoaderOverrides::without_managed_config_for_tests(),
        CloudConfigBundleFixture::loader_with_enterprise_requirement(&requirements),
    );
    let current = manager
        .load_latest_config(Some(workspace.path().to_path_buf()))
        .await?;
    if provider_id == "openai" {
        assert_eq!(current.model_provider.base_url.as_deref(), openai_base_url);
        // Retained threads keep their inference route even if user defaults later change.
        std::fs::write(
            home.path().join("config.toml"),
            "openai_base_url = 'https://eu.api.openai.com/v1'",
        )?;
    }
    manager.check_thread_model_provider(&current).await?;

    let changed = ConfigManager::new_for_tests(
        home.path().to_path_buf(),
        Vec::new(),
        LoaderOverrides::without_managed_config_for_tests(),
        CloudConfigBundleFixture::loader_with_enterprise_requirement(
            requirements.replace(original, replacement),
        ),
    );
    assert_eq!(
        changed
            .check_thread_model_provider(&current)
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied,
    );
    Ok(())
}

struct UnavailableThreadConfig;

impl ThreadConfigLoader for UnavailableThreadConfig {
    fn load(
        &self,
        _context: ThreadConfigContext,
    ) -> ThreadConfigLoaderFuture<'_, Vec<ThreadConfigSource>> {
        Box::pin(async {
            Err(ThreadConfigLoadError::new(
                ThreadConfigLoadErrorCode::RequestFailed,
                /*status_code*/ None,
                "thread config service unavailable",
            ))
        })
    }
}

#[tokio::test]
async fn provider_requirements_do_not_reload_thread_config() -> Result<()> {
    let home = tempdir()?;
    let mut manager = ConfigManager::without_managed_config_for_tests(home.path().to_path_buf());
    manager.thread_config_loader = Arc::new(codex_config::StaticThreadConfigLoader::new(vec![
        ThreadConfigSource::Session(codex_config::SessionThreadConfig {
            model_provider: Some("retained".into()),
            model_providers: toml::from_str("[retained]\nname = 'Retained'")?,
            ..Default::default()
        }),
    ]));
    let current = manager.load_latest_config(/*fallback_cwd*/ None).await?;
    manager.thread_config_loader = Arc::new(UnavailableThreadConfig);
    assert!(
        manager
            .load_latest_config(/*fallback_cwd*/ None)
            .await
            .is_err()
    );
    manager.check_thread_model_provider(&current).await?;
    manager.cloud_config_bundle = Arc::new(RwLock::new(
        CloudConfigBundleFixture::loader_with_enterprise_requirement("model_provider = 'retained'"),
    ));
    let retained = manager
        .load_retained_session_config(&current.config_layer_stack, &current.cwd)
        .await?;
    assert_eq!(retained.model_provider, current.model_provider);
    let factory = current.http_client_factory();
    assert_eq!(retained.http_client_factory(), factory);

    manager.cloud_config_bundle = Arc::new(RwLock::new(
        CloudConfigBundleFixture::loader_with_enterprise_requirement("model_provider = 'other'"),
    ));
    assert_eq!(
        manager
            .check_thread_model_provider(&current)
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied,
    );
    Ok(())
}

#[tokio::test]
async fn provider_requirements_ignore_system_defaults_but_reject_requirement_changes() -> Result<()>
{
    let home = tempdir()?;
    let system_config_path = home.path().join("system-config.toml");
    let requirements_path = home.path().join("requirements.toml");
    let managed_config_path = home.path().join("managed-config.toml");
    let mut overrides = LoaderOverrides::without_managed_config_for_tests();
    overrides.system_config_path = Some(system_config_path.clone());
    overrides.system_requirements_path = Some(requirements_path.clone());
    overrides.managed_config_path = Some(managed_config_path.clone());
    let manager = ConfigManager::new_for_tests(
        home.path().to_path_buf(),
        Vec::new(),
        overrides,
        CloudConfigBundleLoader::default(),
    );
    let current = manager.load_latest_config(/*fallback_cwd*/ None).await?;

    std::fs::write(&system_config_path, "invalid toml !!!")?;
    manager.check_thread_model_provider(&current).await?;

    std::fs::write(&requirements_path, "model_provider = 'other'")?;
    assert_eq!(
        manager
            .check_thread_model_provider(&current)
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied,
    );

    std::fs::write(&requirements_path, "invalid toml !!!")?;
    assert_eq!(
        manager
            .check_thread_model_provider(&current)
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidData,
    );

    std::fs::write(
        &requirements_path,
        "[model_providers.gateway]\nbase_url = 'https://example.test'",
    )?;
    assert_eq!(
        manager
            .check_thread_model_provider(&current)
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidData,
    );
    std::fs::remove_file(requirements_path)?;

    std::fs::write(managed_config_path, "invalid toml !!!")?;
    assert_eq!(
        manager
            .check_thread_model_provider(&current)
            .await
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidData,
    );
    Ok(())
}

#[tokio::test]
async fn provider_requirement_load_errors_reject_input() -> Result<()> {
    let home = tempdir()?;
    let previous = ConfigManager::without_managed_config_for_tests(home.path().to_path_buf())
        .load_latest_config(/*fallback_cwd*/ None)
        .await?;
    for loader in [
        CloudConfigBundleFixture::loader_with_enterprise_requirement("invalid toml !!!"),
        CloudConfigBundleLoader::new(async {
            Err(CloudConfigBundleLoadError::new(
                CloudConfigBundleLoadErrorCode::RequestFailed,
                /*status_code*/ None,
                "policy unavailable",
            ))
        }),
    ] {
        let manager = ConfigManager::new_for_tests(
            home.path().to_path_buf(),
            Vec::new(),
            LoaderOverrides::without_managed_config_for_tests(),
            loader,
        );
        assert!(
            manager
                .check_thread_model_provider(&previous)
                .await
                .is_err()
        );
    }
    Ok(())
}

/// A managed startup selection must disappear when its policy is removed.
#[tokio::test]
async fn catalog_reload_uses_latest_model_provider() -> Result<()> {
    let home = tempdir()?;
    let manager = ConfigManager::new_for_tests(
        home.path().to_path_buf(),
        Vec::new(),
        LoaderOverrides::without_managed_config_for_tests(),
        CloudConfigBundleFixture::loader_with_enterprise_requirement(
            "model_provider = 'gateway'\n[model_providers.gateway]\nname = 'Gateway'\nbase_url = 'https://example.test'",
        ),
    );
    let startup = manager.load_non_project_config().await?;
    assert_eq!(startup.model_provider_id, "gateway");
    manager.clear_chatgpt_config_loader();
    let refreshed = manager
        .load_startup_config(/*fallback_cwd*/ None)
        .await?
        .config;
    assert_eq!(refreshed.model_provider_id, "openai");
    Ok(())
}

/// Invocation overrides and selected profiles still define the current provider.
#[test_case("model_provider", "gateway"; "explicit_provider")]
#[test_case("profile", "gateway-profile"; "selected_profile")]
#[tokio::test]
async fn input_provider_check_uses_effective_selection(key: &str, value: &str) -> Result<()> {
    let home = tempdir()?;
    std::fs::write(
        home.path().join("config.toml"),
        r#"
model_provider = "openai"
[model_providers.gateway]
name = "Gateway"
"#,
    )?;
    let mut loader_overrides = LoaderOverrides::without_managed_config_for_tests();
    let cli_overrides = if key == "profile" {
        std::fs::write(
            home.path().join(format!("{value}.config.toml")),
            "model_provider = 'gateway'\n[model_providers.gateway]\nname = 'Gateway'\n",
        )?;
        loader_overrides.user_config_path = Some(AbsolutePathBuf::from_absolute_path(
            home.path().join(format!("{value}.config.toml")),
        )?);
        loader_overrides.user_config_profile = Some(value.parse()?);
        Vec::new()
    } else {
        vec![(key.into(), TomlValue::String(value.into()))]
    };
    let manager = ConfigManager::new_for_tests(
        home.path().to_path_buf(),
        cli_overrides,
        loader_overrides,
        CloudConfigBundleLoader::default(),
    );
    let current = manager
        .load_latest_config(Some(home.path().to_path_buf()))
        .await?;
    assert_eq!(current.model_provider_id, "gateway");
    manager
        .check_thread_model_provider_for_input(&current)
        .await?;
    let default_manager =
        ConfigManager::without_managed_config_for_tests(home.path().to_path_buf());
    let error = default_manager
        .check_thread_model_provider_for_input(&current)
        .await
        .unwrap_err();
    assert_eq!(
        error
            .get_ref()
            .and_then(|error| error.downcast_ref::<ModelProviderError>()),
        Some(&ModelProviderError::ModelProviderMismatch {
            model_provider: "gateway".into(),
            current_model_provider: "openai".into(),
        })
    );
    Ok(())
}

/// Angelo fork: a turn's provider check builds the whole config only when the config layers changed
/// (`configured_model_provider_id`). The record's provider is replaced by a marker to see whether a check used it.
#[tokio::test]
async fn input_checks_rebuild_the_config_only_when_its_layers_change() -> Result<()> {
    let home = tempdir()?;
    let config_path = home.path().join("config.toml");
    let gateway = "model_provider = 'gateway'\n[model_providers.gateway]\nname = 'Gateway'\n";
    std::fs::write(&config_path, gateway)?;
    let manager = ConfigManager::without_managed_config_for_tests(home.path().to_path_buf());
    let current = manager
        .load_latest_config(Some(home.path().to_path_buf()))
        .await?;
    assert_eq!(current.model_provider_id, "gateway");
    manager
        .check_thread_model_provider_for_input(&current)
        .await?;
    let mark = |manager: &ConfigManager| {
        manager
            .provider_checks_lock()
            .get_mut(current.cwd.as_path())
            .expect("the full build records its provider")
            .model_provider_id = "marker".to_string();
    };
    let mismatch = |error: std::io::Error| {
        error
            .get_ref()
            .and_then(|error| error.downcast_ref::<ModelProviderError>())
            .cloned()
    };

    // Unchanged layers: the next input reuses the recorded provider (here the marker), no full build.
    mark(&manager);
    assert_eq!(
        mismatch(
            manager
                .check_thread_model_provider_for_input(&current)
                .await
                .unwrap_err()
        ),
        Some(ModelProviderError::ModelProviderMismatch {
            model_provider: "gateway".into(),
            current_model_provider: "marker".into(),
        })
    );

    // Any edit to the config, even one unrelated to the provider, builds it again.
    std::fs::write(
        &config_path,
        format!("hide_agent_reasoning = true\n{gateway}"),
    )?;
    manager
        .check_thread_model_provider_for_input(&current)
        .await?;

    // A provider change is still refused, as upstream refuses it.
    mark(&manager);
    std::fs::write(
        &config_path,
        "model_provider = 'openai'\n[model_providers.gateway]\nname = 'Gateway'\n",
    )?;
    assert_eq!(
        mismatch(
            manager
                .check_thread_model_provider_for_input(&current)
                .await
                .unwrap_err()
        ),
        Some(ModelProviderError::ModelProviderMismatch {
            model_provider: "gateway".into(),
            current_model_provider: "openai".into(),
        })
    );

    // A config that no longer loads refuses input and records nothing.
    std::fs::write(&config_path, "model_provider = [")?;
    assert!(
        manager
            .check_thread_model_provider_for_input(&current)
            .await
            .is_err()
    );
    std::fs::write(&config_path, gateway)?;
    manager
        .check_thread_model_provider_for_input(&current)
        .await?;
    Ok(())
}

/// Angelo fork: each working directory keeps its own record, and the record is bounded.
#[tokio::test]
async fn input_check_records_are_per_cwd_and_bounded() -> Result<()> {
    let home = tempdir()?;
    std::fs::write(
        home.path().join("config.toml"),
        "model_provider = 'gateway'\n[model_providers.gateway]\nname = 'Gateway'\n",
    )?;
    let manager = ConfigManager::without_managed_config_for_tests(home.path().to_path_buf());
    let mut folders = Vec::new();
    for _ in 0..(MAX_PROVIDER_CHECKS + 2) {
        let folder = tempdir()?;
        let current = manager
            .load_latest_config(Some(folder.path().to_path_buf()))
            .await?;
        manager
            .check_thread_model_provider_for_input(&current)
            .await?;
        assert!(
            manager
                .provider_checks_lock()
                .contains_key(current.cwd.as_path())
        );
        folders.push(folder);
    }
    assert!(manager.provider_checks_lock().len() <= MAX_PROVIDER_CHECKS);
    Ok(())
}
