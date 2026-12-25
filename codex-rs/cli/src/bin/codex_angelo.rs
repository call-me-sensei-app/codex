//! Slimmed Angelo agent-runtime entrypoint (`codex-angelo`, installed as `codex`).
//!
//! Exposes the complete surface Angelo and its release checks invoke (`--version`, `app-server`
//! with `--ignore-user-config` and schema generation, `login`/`logout`, `debug models`,
//! `features list`, and `--codex-run-as-sandbox-launcher`) while omitting the interactive TUI,
//! `ratatui`/`syntect`/`tree-sitter`, `codex-exec`, `codex-cloud-tasks`, and proxy/daemon CLI
//! subcommands so the bundled Mach-O binary is substantially smaller and faster to start.

use clap::Args;
use clap::CommandFactory;
use clap::FromArgMatches;
use clap::Parser;
use codex_arg0::Arg0DispatchPaths;
use codex_arg0::arg0_dispatch_or_else;
use codex_cli::cloud_config;
use codex_cli::read_access_token_from_stdin;
use codex_cli::read_api_key_from_stdin;
use codex_cli::run_login_status;
use codex_cli::run_login_with_access_token;
use codex_cli::run_login_with_api_key;
use codex_cli::run_login_with_browser;
use codex_cli::run_login_with_device_code;
use codex_cli::run_logout;
use codex_config::LoaderOverrides;
use codex_core::build_models_manager;
use codex_core::config::ConfigBuilder;
use codex_features::FEATURES;
use codex_features::Stage;
use codex_login::AuthManager;
use codex_models_manager::bundled_models_response;
use codex_models_manager::manager::RefreshStrategy;
use codex_utils_cli::CliConfigOverrides;
use codex_utils_cli::collect_config_overrides;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Parser)]
#[clap(
    author,
    version,
    subcommand_negates_reqs = true,
    bin_name = "codex",
    override_usage = "codex [OPTIONS] <COMMAND> [ARGS]"
)]
struct AngeloCli {
    #[clap(flatten)]
    config_overrides: CliConfigOverrides,

    /// Error out when config.toml contains fields that are not recognized by this version of Codex.
    #[arg(long = "strict-config", default_value_t = false)]
    strict_config: bool,

    #[clap(subcommand)]
    subcommand: Subcommand,
}

#[derive(Debug, clap::Subcommand)]
enum Subcommand {
    /// Manage login.
    Login(LoginCommand),

    /// Remove stored authentication credentials.
    Logout(LogoutCommand),

    /// Run the app server or related tooling.
    AppServer(AppServerCommand),

    /// Debugging tools.
    Debug(DebugCommand),

    /// Inspect feature flags.
    Features(FeaturesCli),
}

#[derive(Debug, Parser)]
struct LoginCommand {
    #[clap(skip)]
    config_overrides: CliConfigOverrides,

    #[arg(long = "with-api-key")]
    with_api_key: bool,

    #[arg(long = "with-access-token")]
    with_access_token: bool,

    #[arg(long = "api-key", num_args = 0..=1, default_missing_value = "", value_name = "API_KEY", hide = true)]
    api_key: Option<String>,

    #[arg(long = "device-auth")]
    use_device_code: bool,

    #[arg(long = "experimental_issuer", value_name = "URL", hide = true)]
    issuer_base_url: Option<String>,

    #[arg(long = "experimental_client-id", value_name = "CLIENT_ID", hide = true)]
    client_id: Option<String>,

    #[command(subcommand)]
    action: Option<LoginSubcommand>,
}

#[derive(Debug, clap::Subcommand)]
enum LoginSubcommand {
    /// Show login status.
    Status,
}

#[derive(Debug, Parser)]
struct LogoutCommand {
    #[clap(skip)]
    config_overrides: CliConfigOverrides,
}

#[derive(Debug, Parser)]
struct AppServerCommand {
    #[command(flatten)]
    startup_config: codex_app_server::StartupConfigArgs,

    /// Load frozen cloud skills from a JSON snapshot instead of a live skill service.
    #[arg(long, value_name = "PATH")]
    cloud_skills_snapshot: Option<PathBuf>,

    /// Omit to run the app server; specify a subcommand for tooling.
    #[command(subcommand)]
    subcommand: Option<AppServerSubcommand>,

    #[command(flatten)]
    code_mode_host: codex_app_server::AppServerCodeModeHostArgs,

    /// Error out when config.toml contains fields that are not recognized by this version of Codex.
    #[arg(long = "strict-config", default_value_t = false)]
    strict_config: bool,

    /// Do not load `$CODEX_HOME/config.toml`, `.env` or `AGENTS.md`, and never write them; auth still uses
    /// `CODEX_HOME` (a keyring sign-in needs `-c cli_auth_credentials_store=keyring`).
    #[arg(long = "ignore-user-config", default_value_t = false)]
    ignore_user_config: bool,

    /// Transport endpoint URL. Supported values: `stdio://` (default), `unix://`, `ws://IP:PORT`, `off`.
    #[arg(
        long = "listen",
        value_name = "URL",
        default_value = codex_app_server::AppServerTransport::DEFAULT_LISTEN_URL
    )]
    listen: codex_app_server::AppServerTransport,

    /// Use stdio as the transport (equivalent to `--listen stdio://`).
    #[arg(long = "stdio", conflicts_with = "listen")]
    stdio: bool,

    #[arg(long = "remote-control", hide = true)]
    remote_control: bool,

    #[arg(long, hide = true)]
    managed_daemon: bool,

    #[command(flatten)]
    plugin_mcp_launch: codex_app_server::PluginMcpLaunchArgs,

    #[arg(long = "analytics-default-enabled")]
    analytics_default_enabled: bool,

    #[command(flatten)]
    auth: codex_websocket_auth::WebsocketAuthArgs,
}

#[derive(Debug, clap::Subcommand)]
#[allow(clippy::enum_variant_names)]
enum AppServerSubcommand {
    /// Generate JSON Schema for the app server protocol.
    GenerateJsonSchema(GenerateJsonSchemaCommand),

    /// Generate internal JSON Schema artifacts for Codex tooling.
    #[clap(hide = true)]
    GenerateInternalJsonSchema(GenerateInternalJsonSchemaCommand),
}

#[derive(Debug, Args)]
struct GenerateJsonSchemaCommand {
    #[arg(short = 'o', long = "out", value_name = "DIR")]
    out_dir: PathBuf,
    #[arg(long = "experimental", default_value_t = false)]
    experimental: bool,
}

#[derive(Debug, Args)]
struct GenerateInternalJsonSchemaCommand {
    #[arg(short = 'o', long = "out", value_name = "DIR")]
    out_dir: PathBuf,
}

#[derive(Debug, Parser)]
struct DebugCommand {
    #[command(subcommand)]
    subcommand: DebugSubcommand,
}

#[derive(Debug, clap::Subcommand)]
enum DebugSubcommand {
    /// Render the raw model catalog as JSON.
    Models(DebugModelsCommand),
}

#[derive(Debug, Parser)]
struct DebugModelsCommand {
    /// Skip refresh and dump only the bundled catalog shipped with this binary.
    #[arg(long = "bundled", default_value_t = false)]
    bundled: bool,
}

#[derive(Debug, Parser)]
struct FeaturesCli {
    #[command(subcommand)]
    sub: FeaturesSubcommand,
}

#[derive(Debug, Parser)]
enum FeaturesSubcommand {
    /// List known features with their stage and effective state.
    List,
}

fn stage_str(stage: Stage) -> &'static str {
    match stage {
        Stage::UnderDevelopment => "under development",
        Stage::Experimental { .. } => "experimental",
        Stage::Stable => "stable",
        Stage::Deprecated => "deprecated",
        Stage::Removed => "removed",
    }
}

fn parse_cli() -> Result<AngeloCli, clap::Error> {
    let args: Vec<OsString> = std::env::args_os().collect();
    let mut command = AngeloCli::command();
    let mut matches = command.try_get_matches_from_mut(&args)?;
    let mut cli = AngeloCli::from_arg_matches_mut(&mut matches)
        .map_err(|error| error.format(&mut command))?;
    if !cli.config_overrides.raw_overrides.is_empty() {
        cli.config_overrides = collect_config_overrides(AngeloCli::command(), args)?;
    }
    Ok(cli)
}

fn main() -> anyhow::Result<()> {
    codex_build_info::initialize!();
    let is_sandbox_launcher = std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new("--codex-run-as-sandbox-launcher"));
    if !is_sandbox_launcher {
        // Fast-path synchronous CLI commands (--version, --help, generate-json-schema,
        // debug models --bundled) without creating arg0 tempdirs or a Tokio thread pool.
        let cli = parse_cli().unwrap_or_else(|error| error.exit());
        match &cli.subcommand {
            Subcommand::AppServer(AppServerCommand {
                subcommand: Some(AppServerSubcommand::GenerateJsonSchema(gen_cli)),
                strict_config,
                ignore_user_config,
                ..
            }) if !strict_config && !cli.strict_config && !ignore_user_config => {
                codex_app_server_protocol::generate_json_with_experimental(
                    &gen_cli.out_dir,
                    gen_cli.experimental,
                )?;
                return Ok(());
            }
            Subcommand::AppServer(AppServerCommand {
                subcommand: Some(AppServerSubcommand::GenerateInternalJsonSchema(gen_cli)),
                strict_config,
                ignore_user_config,
                ..
            }) if !strict_config && !cli.strict_config && !ignore_user_config => {
                codex_app_server_protocol::generate_internal_json_schema(&gen_cli.out_dir)?;
                return Ok(());
            }
            Subcommand::Debug(DebugCommand {
                subcommand: DebugSubcommand::Models(cmd),
            }) if cmd.bundled => {
                let catalog = bundled_models_response()?;
                serde_json::to_writer(std::io::stdout(), &catalog)?;
                println!();
                return Ok(());
            }
            _ => {}
        }
    }
    let remote_control_disabled = codex_app_server::take_remote_control_disabled_env();
    arg0_dispatch_or_else(move |arg0_paths: Arg0DispatchPaths| async move {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if std::env::args_os().nth(1).as_deref()
            == Some(std::ffi::OsStr::new("--codex-run-as-sandbox-launcher"))
        {
            anyhow::ensure!(
                std::env::args_os().len() == 2,
                "--codex-run-as-sandbox-launcher does not accept additional arguments"
            );
            return codex_cli::shared_sandbox_launcher::run(arg0_paths.codex_linux_sandbox_exe)
                .await;
        }
        let cli = parse_cli().unwrap_or_else(|error| error.exit());
        let root_config_overrides = cli.config_overrides;
        let root_strict_config = cli.strict_config;

        match cli.subcommand {
            Subcommand::AppServer(app_server_cli) => {
                let AppServerCommand {
                    startup_config,
                    cloud_skills_snapshot,
                    subcommand,
                    code_mode_host,
                    strict_config: app_server_strict_config,
                    ignore_user_config,
                    listen,
                    stdio,
                    remote_control,
                    managed_daemon,
                    plugin_mcp_launch,
                    analytics_default_enabled,
                    auth,
                } = app_server_cli;
                let strict_config = app_server_strict_config || root_strict_config;
                if strict_config && subcommand.is_some() {
                    anyhow::bail!("`--strict-config` is not supported for app-server tooling subcommands");
                }
                if ignore_user_config && subcommand.is_some() {
                    anyhow::bail!("`--ignore-user-config` is not supported for app-server tooling subcommands");
                }
                let app_server_loader_overrides = LoaderOverrides {
                    ignore_user_config,
                    ..Default::default()
                };
                if startup_config.print_startup_config || startup_config.startup_oauth {
                    anyhow::ensure!(
                        subcommand.is_none(),
                        "startup configuration modes cannot run a subcommand"
                    );
                    codex_app_server::print_startup_config(
                        arg0_paths,
                        Ok(root_config_overrides),
                        app_server_loader_overrides,
                        strict_config,
                        startup_config,
                    )
                    .await?;
                    return Ok(());
                }
                match subcommand {
                    None => {
                        let transport = if stdio {
                            codex_app_server::AppServerTransport::Stdio
                        } else {
                            listen
                        };
                        let auth = auth.try_into_settings()?;
                        let runtime_options = codex_app_server::AppServerRuntimeOptions {
                            cloud_skills_snapshot,
                            code_mode_host_transport: code_mode_host.into(),
                            managed_daemon,
                            plugin_mcp_launch,
                            remote_control_startup_mode: match (remote_control, remote_control_disabled) {
                                (true, _) => codex_app_server::RemoteControlStartupMode::EnabledEphemeral,
                                (false, true) => codex_app_server::RemoteControlStartupMode::DisabledEphemeral,
                                (false, false) => codex_app_server::RemoteControlStartupMode::ResolvePersisted,
                            },
                            ..Default::default()
                        };
                        let exit = codex_app_server::run_main_with_transport_options(
                            arg0_paths,
                            root_config_overrides,
                            app_server_loader_overrides,
                            strict_config,
                            analytics_default_enabled,
                            transport,
                            codex_protocol::protocol::SessionSource::VSCode,
                            auth,
                            runtime_options,
                        )
                        .await?;
                        if exit == codex_app_server::AppServerExit::Forced {
                            std::process::exit(0);
                        }
                    }
                    Some(AppServerSubcommand::GenerateJsonSchema(gen_cli)) => {
                        codex_app_server_protocol::generate_json_with_experimental(
                            &gen_cli.out_dir,
                            gen_cli.experimental,
                        )?;
                    }
                    Some(AppServerSubcommand::GenerateInternalJsonSchema(gen_cli)) => {
                        codex_app_server_protocol::generate_internal_json_schema(&gen_cli.out_dir)?;
                    }
                }
            }
            Subcommand::Login(mut login_cli) => {
                login_cli.config_overrides = root_config_overrides;
                match login_cli.action {
                    Some(LoginSubcommand::Status) => {
                        run_login_status(login_cli.config_overrides).await;
                    }
                    None => {
                        if login_cli.with_api_key && login_cli.with_access_token {
                            eprintln!("Choose one login credential source: --with-api-key or --with-access-token.");
                            std::process::exit(1);
                        } else if login_cli.use_device_code {
                            run_login_with_device_code(
                                login_cli.config_overrides,
                                login_cli.issuer_base_url,
                                login_cli.client_id,
                            )
                            .await;
                        } else if login_cli.api_key.is_some() {
                            eprintln!("The --api-key flag is no longer supported. Pipe the key instead.");
                            std::process::exit(1);
                        } else if login_cli.with_api_key {
                            let api_key = read_api_key_from_stdin();
                            run_login_with_api_key(login_cli.config_overrides, api_key).await;
                        } else if login_cli.with_access_token {
                            let access_token = read_access_token_from_stdin();
                            run_login_with_access_token(login_cli.config_overrides, access_token).await;
                        } else {
                            run_login_with_browser(login_cli.config_overrides).await;
                        }
                    }
                }
            }
            Subcommand::Logout(mut logout_cli) => {
                logout_cli.config_overrides = root_config_overrides;
                run_logout(logout_cli.config_overrides).await;
            }
            Subcommand::Debug(DebugCommand {
                subcommand: DebugSubcommand::Models(cmd),
            }) => {
                let catalog = if cmd.bundled {
                    bundled_models_response()?
                } else {
                    let cli_overrides = root_config_overrides
                        .parse_overrides()
                        .map_err(anyhow::Error::msg)?;
                    let config = ConfigBuilder::default()
                        .cli_overrides(cli_overrides)
                        .build()
                        .await?;
                    let auth_manager =
                        AuthManager::shared_from_config(&config, true).await?;
                    let runtime_auth = if config.model_catalog.is_none()
                        && config
                            .features
                            .enabled(codex_features::Feature::RuntimeAgentInstances)
                    {
                        let installation_id =
                            codex_core::resolve_installation_id(&config.codex_home).await?;
                        codex_core::build_runtime_auth_manager(
                            &config,
                            Arc::clone(&auth_manager),
                            &installation_id,
                        )
                    } else {
                        None
                    };
                    let models_manager = build_models_manager(&config, auth_manager, runtime_auth);
                    models_manager
                        .raw_model_catalog(
                            RefreshStrategy::OnlineIfUncached,
                            config.http_client_factory(),
                        )
                        .await
                };
                serde_json::to_writer(std::io::stdout(), &catalog)?;
                println!();
            }
            Subcommand::Features(FeaturesCli {
                sub: FeaturesSubcommand::List,
            }) => {
                let config =
                    cloud_config::load_config(&root_config_overrides, LoaderOverrides::default())
                        .await?;
                let mut rows = Vec::with_capacity(FEATURES.len());
                let mut name_width = 0;
                let mut stage_width = 0;
                for def in FEATURES {
                    let name = def.key;
                    let stage = stage_str(def.stage);
                    let enabled = config.features.enabled(def.id);
                    name_width = name_width.max(name.len());
                    stage_width = stage_width.max(stage.len());
                    rows.push((name, stage, enabled));
                }
                rows.sort_unstable_by_key(|(name, _, _)| *name);
                for (name, stage, enabled) in rows {
                    println!("{name:<name_width$}  {stage:<stage_width$}  {enabled}");
                }
            }
        }
        Ok(())
    })
}
