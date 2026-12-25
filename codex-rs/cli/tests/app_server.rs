use std::path::Path;

use anyhow::Result;
use app_test_support::app_server_json_shutdown_event;
use predicates::str::contains;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;

fn codex_command(codex_home: &Path) -> Result<assert_cmd::Command> {
    let mut cmd = assert_cmd::Command::new(codex_utils_cargo_bin::cargo_bin("codex")?);
    cmd.env("CODEX_HOME", codex_home)
        .env_remove("CODEX_ACCESS_TOKEN")
        .env_remove("CODEX_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENAI_FEDERATION_RULE_ID")
        .env_remove("OPENAI_IDENTITY_TOKEN_FILE")
        .env_remove("OPENAI_WORKLOAD_IDENTITY_CONTEXT");
    Ok(cmd)
}

#[test]
fn strict_config_rejects_unknown_config_fields_for_app_server() -> Result<()> {
    let codex_home = TempDir::new()?;
    std::fs::write(
        codex_home.path().join("config.toml"),
        r#"
foo = "bar"
"#,
    )?;

    let mut cmd = codex_command(codex_home.path())?;
    cmd.args(["app-server", "--strict-config", "--listen", "off"])
        .assert()
        .failure()
        .stderr(contains("unknown configuration field"));

    Ok(())
}

#[test]
fn startup_helpers_report_unknown_overrides_as_json() -> Result<()> {
    let home = TempDir::new()?;
    let args = ["-c", "features.future_toggle=true", "app-server"];
    let print = codex_command(home.path())?
        .args(args)
        .arg("--print-startup-config")
        .assert()
        .failure();
    let response: serde_json::Value = serde_json::from_slice(&print.get_output().stdout)?;
    assert_eq!(response["error"]["data"]["reason"], "configLoad");

    let oauth = codex_command(home.path())?
        .args(args)
        .arg("--startup-oauth")
        .write_stdin(r#"{"id":"probe","method":"configRequirements/read"}"#)
        .assert()
        .success();
    let reply: serde_json::Value = serde_json::from_slice(&oauth.get_output().stdout)?;
    assert_eq!(reply["id"], "probe");
    assert_eq!(reply["error"], response["error"]);
    Ok(())
}

#[test]
fn app_server_preserves_config_overrides_across_subcommand() -> Result<()> {
    let home = TempDir::new()?;
    codex_command(home.path())?
        .args([
            "-c",
            "missing-equals",
            "app-server",
            "--print-startup-config",
            "-c",
            "model=example",
        ])
        .assert()
        .failure()
        .stdout(contains("Invalid override (missing '='): missing-equals"));
    Ok(())
}

#[test]
fn agents_accept_interactive_configuration_overrides() -> Result<()> {
    let codex_home = TempDir::new()?;

    for args in [
        ["-c", "features.multi_agent_mode=true", "agents"].as_slice(),
        ["--enable", "multi_agent_mode", "agents"].as_slice(),
        ["--yolo", "agents"].as_slice(),
        ["--no-daemon", "agents"].as_slice(),
        ["agents", "--no-daemon"].as_slice(),
        ["--search", "agents"].as_slice(),
        ["--model", "gpt-5", "agents"].as_slice(),
        ["--approve-for-me", "agents"].as_slice(),
        ["--cd", ".", "agents"].as_slice(),
    ] {
        let mut cmd = codex_command(codex_home.path())?;
        cmd.env("TERM", "xterm-256color").args(args);

        cmd.assert()
            .failure()
            .stderr(contains("stdin is not a terminal"));
    }

    Ok(())
}

#[test]
fn agents_reject_inputs_that_cannot_be_applied() -> Result<()> {
    let codex_home = TempDir::new()?;

    for (args, expected_error) in [
        (
            ["--image=image.png", "agents"].as_slice(),
            "does not accept an initial prompt or images",
        ),
        (
            ["--oss", "agents", "--remote", "ws://127.0.0.1:4512"].as_slice(),
            "cannot apply local provider or additional-directory overrides",
        ),
        (
            [
                "--add-dir",
                ".",
                "agents",
                "--remote",
                "ws://127.0.0.1:4512",
            ]
            .as_slice(),
            "cannot apply local provider or additional-directory overrides",
        ),
        (
            [
                "-c",
                "sandbox_workspace_write.writable_roots=[\"../shared\"]",
                "agents",
                "--remote",
                "ws://127.0.0.1:4512",
            ]
            .as_slice(),
            "cannot apply local provider or additional-directory overrides",
        ),
    ] {
        let mut cmd = codex_command(codex_home.path())?;
        cmd.args(args)
            .assert()
            .failure()
            .stderr(contains(expected_error));
    }

    Ok(())
}

#[test]
fn app_server_respects_nonempty_log_filters_for_migration_warnings() -> Result<()> {
    let home = TempDir::new()?;
    for (filter, count) in [("", 1), ("error", 0)] {
        codex_command(home.path())?
            .env("RUST_LOG", filter)
            .current_dir(home.path())
            .args(["app-server", "-c", "log_dir=logs"])
            .write_stdin("")
            .assert()
            .success()
            .stderr(contains("Use --log-dir <DIR>.").count(count));
    }
    Ok(())
}

#[test]
fn app_server_emits_json_info_events() -> Result<()> {
    let codex_home = TempDir::new()?;
    let event = app_server_json_shutdown_event("codex", &["app-server"], codex_home.path())?;

    assert_eq!(
        event,
        json!({
            "level": "INFO",
            "fields": {
                "message": "processor task exited",
                "exit_reason": "stdio_connection_closed",
                "remaining_connection_count": 0,
                "shutdown_forced": false,
            },
            "target": "codex_app_server",
        })
    );

    Ok(())
}

#[test]
fn managed_daemon_rejects_the_server_login_method() -> Result<()> {
    let home = TempDir::new()?;
    codex_command(home.path())?
        .args([
            "app-server",
            "--forced-login-method",
            "api",
            "daemon",
            "version",
        ])
        .assert()
        .failure()
        .stderr(contains("server startup flags require a direct"));
    Ok(())
}

#[test]
fn app_server_log_dir_is_relative_to_the_launch_directory() -> Result<()> {
    let home = TempDir::new()?;
    let launch_dir = TempDir::new()?;
    codex_command(home.path())?
        .env_remove("CODEX_SQLITE_HOME")
        .env_remove("RUST_LOG")
        .env("LOG_FORMAT", "json")
        .current_dir(launch_dir.path())
        .args([
            "app-server",
            "--log-dir",
            "server's logs",
            "-c",
            "log_dir=legacy",
        ])
        .write_stdin("")
        .assert()
        .success()
        .stderr(contains(
            r#""message":"-c/--config for log_dir is deprecated. Use --log-dir <DIR>.""#,
        ));
    assert!(
        launch_dir
            .path()
            .join("server's logs/logs_2.sqlite")
            .is_file()
    );
    Ok(())
}

#[test]
fn app_server_warns_when_explicit_log_dir_is_a_file() -> Result<()> {
    let home = TempDir::new()?;
    let file = home.path().join("blocked");
    std::fs::write(&file, "not a directory")?;
    codex_command(home.path())?
        .env_remove("CODEX_SQLITE_HOME")
        .env_remove("RUST_LOG")
        .env("LOG_FORMAT", "json")
        .args(["app-server", "--log-dir"])
        .arg(&file)
        .write_stdin("")
        .assert()
        .success()
        .stderr(contains(r#""event.name":"diagnostic_database_unavailable""#).count(1));
    Ok(())
}

#[test]
fn tui_without_daemon_explains_log_dir_paths_without_a_restart() -> Result<()> {
    for (provider, flags) in [
        ("ollama", &["--no-daemon"][..]),
        ("ollama", &["--oss", "--local-provider", "custom"]),
        ("custom", &["--oss"]),
    ] {
        let home = TempDir::new()?;
        std::fs::write(
            home.path().join("config.toml"),
            format!(
                r#"
oss_provider = "{provider}"
[model_providers.custom]
name = "Custom"
base_url = "http://127.0.0.1:1/v1"
"#
            ),
        )?;
        codex_command(home.path())?
            .env("TERM", "xterm-256color")
            .env_remove("CODEX_EXEC_SERVER_URL")
            .env_remove("CODEX_OSS_BASE_URL")
            .env_remove("CODEX_OSS_PORT")
            .args(flags)
            .args(["-c", "log_dir=logs", "--model", "example"])
            .current_dir(home.path())
            .assert()
            .stderr(contains("-c/--config is deprecated for log_dir."))
            .stderr(contains("Save defaults in config.toml"))
            .stderr(contains("Use an absolute path for log_dir.").count(1))
            .stderr(contains(
                "Relative paths start in the folder containing config.toml.",
            ))
            .stderr(contains("restart the Codex background server").count(0));
    }
    Ok(())
}

#[test]
fn tui_groups_model_and_file_guidance_into_one_warning() -> Result<()> {
    let home = TempDir::new()?;
    let output = codex_command(home.path())?
        .env("TERM", "xterm-256color")
        .env_remove("CODEX_EXEC_SERVER_URL")
        .args(["--config", "model=private-model", "-c", "log_dir=logs"])
        .current_dir(home.path())
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let hints = stderr
        .lines()
        .filter(|line| line.contains("-c/--config") && line.contains("deprecated"))
        .collect::<Vec<_>>()
        .join("\n");
    // Elevated Windows launches always use an embedded server.
    #[cfg(windows)]
    let elevated = codex_app_server_daemon::is_elevated()?;
    #[cfg(not(windows))]
    let elevated = false;
    let without_restart =
        hints.strip_suffix(" If logs stay in the old folder, restart the Codex background server.");
    assert_eq!(without_restart.is_some(), !elevated);
    insta::assert_snapshot!(without_restart.unwrap_or(&hints), @"Warning: -c/--config is deprecated for model, log_dir. Use --model <MODEL> for new conversations. Save defaults in config.toml. Use an absolute path for log_dir. Relative paths start in the folder containing config.toml.");
    Ok(())
}

#[test]
fn exec_explains_how_to_keep_the_same_log_dir() -> Result<()> {
    let home = TempDir::new()?;
    codex_command(home.path())?
        .args(["exec", "--config", "log_dir=logs"])
        .write_stdin("")
        .current_dir(home.path())
        .assert()
        .stderr(contains("Use an absolute path to keep the same location."))
        .stderr(contains("directory containing config.toml"));
    Ok(())
}

#[test]
fn app_server_keeps_sqlite_logs_in_overridden_sqlite_home() -> Result<()> {
    let home = TempDir::new()?;
    let sqlite_home = TempDir::new()?;
    std::fs::write(
        home.path().join("config.toml"),
        "[features]\nplugins = false\n",
    )?;

    codex_command(home.path())?
        .env("CODEX_SQLITE_HOME", sqlite_home.path())
        .env(
            "CODEX_APP_SERVER_MANAGED_CONFIG_PATH",
            home.path().join("managed_config.toml"),
        )
        .arg("app-server")
        .write_stdin("")
        .assert()
        .success();

    assert!(sqlite_home.path().join("state_5.sqlite").is_file());
    assert!(std::fs::metadata(sqlite_home.path().join("logs_2.sqlite"))?.len() > 0);
    assert!(!home.path().join("logs_2.sqlite").exists());
    assert!(!home.path().join("log/logs_2.sqlite").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn app_server_preserves_the_existing_sqlite_logs_symlink() -> Result<()> {
    let home = TempDir::new()?;
    let external_logs = TempDir::new()?;
    let target = external_logs.path().join("logs_2.sqlite");
    let link = home.path().join("logs_2.sqlite");
    std::os::unix::fs::symlink(&target, &link)?;
    std::fs::write(
        home.path().join("config.toml"),
        "[features]\nplugins = false\n",
    )?;

    codex_command(home.path())?
        .env_remove("CODEX_SQLITE_HOME")
        .env(
            "CODEX_APP_SERVER_MANAGED_CONFIG_PATH",
            home.path().join("managed_config.toml"),
        )
        .arg("app-server")
        .write_stdin("")
        .assert()
        .success();

    assert_eq!(std::fs::read_link(&link)?, target);
    assert!(std::fs::metadata(&target)?.len() > 0);
    assert!(home.path().join("state_5.sqlite").is_file());
    assert!(!home.path().join("log/logs_2.sqlite").exists());
    Ok(())
}

#[test]
fn print_startup_config_preserves_project_login_restrictions() -> Result<()> {
    let home = TempDir::new()?;
    let project = TempDir::new()?;
    let project_key =
        serde_json::to_string(&codex_config::loader::project_trust_key(project.path()))?;
    std::fs::write(
        home.path().join("config.toml"),
        format!("[projects.{project_key}]\ntrust_level = \"trusted\"\n"),
    )?;
    std::fs::create_dir(project.path().join(".git"))?;
    std::fs::create_dir(project.path().join(".codex"))?;
    for method in ["chatgpt", "api"] {
        std::fs::write(
            project.path().join(".codex/config.toml"),
            format!("forced_login_method = '{method}'\n"),
        )?;
        for sign_out in [None, Some("--startup-sign-out")] {
            let mut command = codex_command(home.path())?;
            command
                .current_dir(project.path())
                .args(["app-server", "--print-startup-config"])
                .args(sign_out);
            let output = command.assert().success();
            let value: serde_json::Value = serde_json::from_slice(&output.get_output().stdout)?;
            assert_eq!(
                value["configRequirements"]["requirements"]["allowedLoginMethods"],
                json!([method])
            );
        }
    }
    Ok(())
}

#[test]
fn print_startup_config_rejects_sign_out_with_environment_access_token() -> Result<()> {
    let home = TempDir::new()?;
    let auth_path = home.path().join("auth.json");
    let saved_auth = br#"{"OPENAI_API_KEY":"saved-test-key"}"#;
    std::fs::write(&auth_path, saved_auth)?;
    for token in ["at-test-token", "header.payload.signature"] {
        let output = codex_command(home.path())?
            .env("CODEX_ACCESS_TOKEN", token)
            .args(["app-server", "--print-startup-config", "--startup-sign-out"])
            .assert()
            .failure();
        let value: serde_json::Value = serde_json::from_slice(&output.get_output().stdout)?;
        assert_eq!(
            value["error"]["message"],
            "Configured external authentication is owned by the app-server host and cannot be changed during startup recovery."
        );
        assert_eq!(std::fs::read(&auth_path)?, saved_auth);
    }
    Ok(())
}

#[test]
fn print_startup_config_validates_configuration() -> Result<()> {
    let home = TempDir::new()?;
    let config_path = home.path().join("config.toml");
    for (config, strict_arg, error) in [
        ("[broken\n", None, Some("failed to load configuration")),
        (
            "unknown_future_setting = true\n",
            Some("--strict-config"),
            Some("unknown configuration field"),
        ),
        ("unknown_future_setting = true\n", None, None),
    ] {
        std::fs::write(&config_path, config)?;
        let output = codex_command(home.path())?
            .args(["app-server", "--print-startup-config"])
            .args(strict_arg)
            .assert();
        let value: serde_json::Value = serde_json::from_slice(&output.get_output().stdout)?;
        if let Some(error) = error {
            output.failure().stdout(contains(error));
            assert_eq!(value["error"]["data"]["reason"], "configLoad");
            assert_eq!(
                Path::new(value["error"]["data"]["filePath"].as_str().unwrap()).canonicalize()?,
                config_path.canonicalize()?
            );
            assert!(value["error"]["data"]["line"].as_u64().is_some());
            assert!(value.get("configRequirements").is_none());
        } else {
            output.success();
            assert_eq!(value["appServerVersion"], env!("CARGO_PKG_VERSION"));
            assert!(value["configRequirements"].get("requirements").is_some());
            assert!(value.get("config").is_none());
        }
    }
    Ok(())
}

#[tokio::test]
async fn print_startup_config_is_independent_of_a_locked_history_database() -> Result<()> {
    use sqlx::Executor;
    use std::time::Duration;
    use tokio::process::Command;
    use tokio::time::timeout;

    let home = TempDir::new()?;
    let sqlite = TempDir::new()?;
    let binary = codex_utils_cargo_bin::cargo_bin("codex")?;
    let mut command = Command::new(&binary);
    command
        .env("CODEX_HOME", home.path())
        .env("CODEX_SQLITE_HOME", sqlite.path())
        .env_remove("CODEX_ACCESS_TOKEN")
        .env_remove("CODEX_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENAI_FEDERATION_RULE_ID")
        .env_remove("OPENAI_IDENTITY_TOKEN_FILE")
        .env_remove("OPENAI_WORKLOAD_IDENTITY_CONTEXT")
        .args(["app-server", "--print-startup-config"])
        .kill_on_drop(true);
    let baseline = timeout(Duration::from_secs(10), command.output()).await??;
    assert!(baseline.status.success());
    let path = sqlite.path().join("state_5.sqlite");
    let sqlite_config = codex_state::SqliteConfig::new_for_testing(
        codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(sqlite.path())?,
    );
    let pool = sqlite_config.open_read_write_pool(&path).await?;
    let mut database = pool.acquire().await?;
    database
        .execute("CREATE TABLE synthetic_history (id INTEGER)")
        .await?;
    database.execute("PRAGMA journal_mode=DELETE").await?;
    let readers = sqlite_config
        .open_read_only_pool(&path, Some(Duration::ZERO))
        .await?;
    let mut reader = readers.acquire().await?;
    database.execute("BEGIN EXCLUSIVE").await?;
    assert!(
        reader
            .execute("SELECT * FROM synthetic_history")
            .await
            .is_err()
    );
    let before = std::fs::read(&path)?;
    let output = timeout(Duration::from_secs(10), command.output()).await??;
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout)?,
        serde_json::from_slice::<serde_json::Value>(&baseline.stdout)?
    );
    assert_eq!(std::fs::read(&path)?, before);

    database.execute("ROLLBACK").await?;
    Ok(())
}

/// Angelo fork: `codex app-server --ignore-user-config` reads no `$CODEX_HOME/config.toml` (as `codex exec` does)
/// and refuses to write it, while the sign-in saved in CODEX_HOME and the `-c` overrides still apply.
#[tokio::test]
async fn ignore_user_config_skips_config_toml_but_keeps_auth_and_overrides() -> Result<()> {
    use app_test_support::TestAppServer;
    use codex_app_server_protocol::Account;
    use codex_app_server_protocol::ConfigReadParams;
    use codex_app_server_protocol::ConfigReadResponse;
    use codex_app_server_protocol::ConfigValueWriteParams;
    use codex_app_server_protocol::GetAccountParams;
    use codex_app_server_protocol::GetAccountResponse;
    use codex_app_server_protocol::MergeStrategy;
    use codex_app_server_protocol::RequestId;
    use std::time::Duration;
    use tokio::time::timeout;

    let codex_home = TempDir::new()?;
    let user_config = "model = \"from-user-config\"\nnotify = [\"user-notify-program\", \"--from-user-config\"]\n";
    std::fs::write(codex_home.path().join("config.toml"), user_config)?;
    std::fs::write(
        codex_home.path().join("auth.json"),
        br#"{"OPENAI_API_KEY":"sk-saved-test-key"}"#,
    )?;
    let program = codex_utils_cargo_bin::cargo_bin("codex")?;
    for (extra, expected_model, expect_user_notify) in [
        (&[][..], Some("from-user-config"), true),
        (&["--ignore-user-config"][..], None, false),
        (
            &["--ignore-user-config", "-c", "model=\"from-cli\""][..],
            Some("from-cli"),
            false,
        ),
    ] {
        let mut args = vec!["-c", "features.plugins=false", "app-server"];
        args.extend_from_slice(extra);
        let mut app_server = TestAppServer::builder()
            .with_program(&program)
            .with_codex_home(codex_home.path())
            // The CLI does not accept the standalone app-server's test-only flag.
            .with_plugin_startup_tasks()
            .without_auto_env()
            .with_args(&args)
            .build_initialized_with_timeout(Duration::from_secs(30))
            .await?;
        // The test harness adds its own settings to config.toml at launch: compare with the file as launched.
        let launched_config = std::fs::read_to_string(codex_home.path().join("config.toml"))?;
        let config_id = app_server
            .send_config_read_request(ConfigReadParams {
                include_layers: false,
                exclude_origins: None,
                cwd: None,
            })
            .await?;
        let config: ConfigReadResponse =
            timeout(Duration::from_secs(30), app_server.read_response(config_id)).await??;
        let config = serde_json::to_value(&config.config)?;
        let model = config["model"].as_str();
        if let Some(expected_model) = expected_model {
            assert_eq!(model, Some(expected_model), "{extra:?}");
        } else {
            assert_ne!(model, Some("from-user-config"), "{extra:?}");
        }
        assert_eq!(
            config["notify"] == json!(["user-notify-program", "--from-user-config"]),
            expect_user_notify,
            "{extra:?}: notify {}",
            config["notify"]
        );
        let account_id = app_server
            .send_get_account_request(GetAccountParams {
                refresh_token: false,
            })
            .await?;
        let account: GetAccountResponse = timeout(
            Duration::from_secs(30),
            app_server.read_response(account_id),
        )
        .await??;
        assert_eq!(account.account, Some(Account::ApiKey {}), "{extra:?}");
        if expect_user_notify {
            continue;
        }
        // A file this process does not load is never edited by it either.
        let write_id = app_server
            .send_config_value_write_request(ConfigValueWriteParams {
                file_path: None,
                key_path: "model".to_string(),
                value: json!("written-by-app-server"),
                merge_strategy: MergeStrategy::Replace,
                expected_version: None,
            })
            .await?;
        let error = timeout(
            Duration::from_secs(30),
            app_server.read_stream_until_error_message(RequestId::Integer(write_id)),
        )
        .await??;
        assert!(
            error.error.message.contains("--ignore-user-config"),
            "{extra:?}: {}",
            error.error.message
        );
        assert_eq!(
            error
                .error
                .data
                .as_ref()
                .and_then(|data| data.get("config_write_error_code")),
            Some(&json!("configLayerReadonly")),
            "{extra:?}"
        );
        assert_eq!(
            std::fs::read_to_string(codex_home.path().join("config.toml"))?,
            launched_config
        );
    }
    Ok(())
}

#[test]
fn ignore_user_config_is_refused_for_app_server_subcommands() -> Result<()> {
    let codex_home = TempDir::new()?;
    codex_command(codex_home.path())?
        .args(["app-server", "--ignore-user-config", "daemon", "bootstrap"])
        .assert()
        .failure()
        .stderr(contains(
            "`--ignore-user-config` is not supported for `codex app-server daemon bootstrap`",
        ));
    Ok(())
}

/// Angelo fork: under `--ignore-user-config` the person's `$CODEX_HOME/AGENTS.md` reaches no thread, a writable cwd
/// writes no project trust into `config.toml`, and the requests that exist to edit `$CODEX_HOME` (skills config,
/// marketplaces) are refused. The same launch without the flag shows each fixture is live.
#[tokio::test]
async fn ignore_user_config_reads_no_agents_md_and_writes_nothing_into_codex_home() -> Result<()> {
    use app_test_support::TestAppServer;
    use codex_app_server_protocol::RequestId;
    use codex_app_server_protocol::SandboxMode;
    use codex_app_server_protocol::ThreadStartParams;
    use codex_app_server_protocol::ThreadStartResponse;
    use std::time::Duration;
    use tokio::time::timeout;

    let program = codex_utils_cargo_bin::cargo_bin("codex")?;
    for ignore in [false, true] {
        let codex_home = TempDir::new()?;
        let user_config = "notify = [\"user-notify-program\"]\n";
        std::fs::write(codex_home.path().join("config.toml"), user_config)?;
        std::fs::write(
            codex_home.path().join("AGENTS.md"),
            "the person's global instructions",
        )?;
        std::fs::write(
            codex_home.path().join("auth.json"),
            br#"{"OPENAI_API_KEY":"sk-saved-test-key"}"#,
        )?;
        let workspace = TempDir::new()?;
        std::fs::create_dir(workspace.path().join(".git"))?;
        // A project's own config applies only once the project is trusted.
        std::fs::create_dir(workspace.path().join(".codex"))?;
        std::fs::write(
            workspace.path().join(".codex/config.toml"),
            "model = \"from-project\"\n",
        )?;
        // Both launches name the same provider on the command line: no request is sent to it here.
        let mut args = vec![
            "-c",
            "features.plugins=false",
            "-c",
            "model_provider=\"mock_provider\"",
            "-c",
            "model_providers.mock_provider.name=\"Mock\"",
            "-c",
            "model_providers.mock_provider.base_url=\"http://127.0.0.1:9/v1\"",
            "-c",
            "model_providers.mock_provider.wire_api=\"responses\"",
            "app-server",
        ];
        if ignore {
            args.push("--ignore-user-config");
        }
        let mut app_server = TestAppServer::builder()
            .with_program(&program)
            .with_codex_home(codex_home.path())
            .with_plugin_startup_tasks()
            .without_auto_env()
            .with_args(&args)
            .build_initialized_with_timeout(Duration::from_secs(30))
            .await?;
        // The test harness adds its own settings to config.toml at launch: compare with the file as launched.
        let launched_config = std::fs::read_to_string(codex_home.path().join("config.toml"))?;
        assert!(launched_config.contains(user_config), "{launched_config}");

        let start_id = app_server
            .send_thread_start_request(ThreadStartParams {
                cwd: Some(workspace.path().display().to_string()),
                sandbox: Some(SandboxMode::WorkspaceWrite),
                ..Default::default()
            })
            .await?;
        let started: ThreadStartResponse =
            timeout(Duration::from_secs(30), app_server.read_response(start_id)).await??;
        let global_agents = std::fs::canonicalize(codex_home.path().join("AGENTS.md"))?;
        let reads_global_agents = started.instruction_sources.iter().any(|source| {
            std::fs::canonicalize(source.as_str()).is_ok_and(|path| path == global_agents)
        });
        assert_eq!(
            reads_global_agents, !ignore,
            "ignore={ignore}: {:?}",
            started.instruction_sources
        );
        // Without the flag the trust written for the writable cwd loads the project's config; with it, neither the
        // persisted nor an in-memory trust does.
        assert_eq!(
            started.model == "from-project",
            !ignore,
            "ignore={ignore}: {}",
            started.model
        );
        let config_after = std::fs::read_to_string(codex_home.path().join("config.toml"))?;
        if ignore {
            assert_eq!(config_after, launched_config, "ignore={ignore}");
        } else {
            // Without the flag a writable cwd records project trust in the person's config.toml.
            assert!(
                !launched_config.contains("[projects.") && config_after.contains("[projects."),
                "ignore={ignore}: config.toml after thread/start:\n{config_after}"
            );
        }
        if !ignore {
            continue;
        }

        for (method, params) in [
            (
                "skills/config/write",
                Some(json!({"name": "some-skill", "enabled": false})),
            ),
            (
                "externalAgentConfig/import",
                Some(json!({"migrationItems": []})),
            ),
            (
                "marketplace/add",
                Some(json!({"source": "https://example.invalid/marketplace.git"})),
            ),
            (
                "marketplace/remove",
                Some(json!({"marketplaceName": "some-marketplace"})),
            ),
            ("marketplace/upgrade", Some(json!({}))),
            ("plugin/install", Some(json!({"pluginName": "some-plugin"}))),
            (
                "plugin/uninstall",
                Some(json!({"pluginId": "some-plugin@some-marketplace"})),
            ),
            ("plugin/reconcile", Some(json!({}))),
            (
                "plugin/share/checkout",
                Some(json!({"remotePluginId": "some-share"})),
            ),
            (
                "plugin/share/save",
                Some(json!({"pluginPath": workspace.path().join("plugin").display().to_string()})),
            ),
            (
                "plugin/share/delete",
                Some(json!({"remotePluginId": "some-share"})),
            ),
            ("memory/reset", None),
            (
                "windowsSandbox/setupStart",
                Some(json!({"mode": "unelevated"})),
            ),
        ] {
            let request_id = app_server.send_raw_request(method, params).await?;
            let error = timeout(
                Duration::from_secs(30),
                app_server.read_stream_until_error_message(RequestId::Integer(request_id)),
            )
            .await??;
            assert!(
                error.error.message.contains("--ignore-user-config"),
                "{method}: {}",
                error.error.message
            );
        }
        assert_eq!(
            std::fs::read_to_string(codex_home.path().join("config.toml"))?,
            launched_config
        );
    }
    Ok(())
}
