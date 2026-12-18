//! `auritype-cloud-helper` entry point. See the library docs for the two roles.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use auri_cloud_helper::credential::{
    self, CmdError, EXIT_INTERNAL, EXIT_INVALID, EXIT_OK, EXIT_UNAVAILABLE,
};
use auri_cloud_helper::{config, server, LlmBackend, ServerOptions, IDLE_EXIT_SECS};
use auri_cloud_proto::default_socket_path;
use clap::{Parser, Subcommand};
use tracing::{error, info};
use tracing_subscriber::filter::LevelFilter;

#[derive(Parser, Debug)]
#[command(
    name = "auritype-cloud-helper",
    version,
    about = "AuriType optional cloud sidecar (ADR-0019). Without a subcommand: run the daemon.",
    after_help = "Exit codes (credential subcommands): 0 ok, 2 invalid input, 6 Secret Service \
                  unavailable/locked, 8 internal."
)]
struct Cli {
    /// Config file with the [llm] section (default: $AURI_CONFIG_PATH, else
    /// $XDG_CONFIG_HOME/auritype/config.toml).
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Listen path (default: $XDG_RUNTIME_DIR/auritype/cloud.sock). Ignored when
    /// systemd passes the socket (LISTEN_FDS=1).
    #[arg(long, value_name = "PATH")]
    socket: Option<PathBuf>,
    /// Exit after this many idle seconds with no in-flight request (0 = never).
    #[arg(long, value_name = "SECS", default_value_t = IDLE_EXIT_SECS)]
    idle_exit_secs: u64,
    /// Log verbosity: -v info, -vv debug, -vvv trace (or AURI_CLOUD_HELPER_LOG=level).
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Run the daemon (default).
    Serve,
    /// Manage the LLM API key in Secret Service. Secrets are read from stdin only.
    Credential {
        #[command(subcommand)]
        action: CredAction,
    },
}

#[derive(Subcommand, Debug)]
enum CredAction {
    /// Store the secret read from stdin for PROVIDER.
    Store { provider: String },
    /// Delete every stored secret for PROVIDER.
    Delete { provider: String },
    /// Print `configured` | `not-configured` | `locked` (exit 6 when locked).
    Status { provider: String },
    /// Move a legacy plaintext [llm].api_key out of a config file into Secret Service.
    MigrateLegacy {
        /// Config file to migrate (default: the user config path).
        config_path: Option<PathBuf>,
    },
}

fn init_logging(verbose: u8) {
    let level = std::env::var("AURI_CLOUD_HELPER_LOG")
        .ok()
        .and_then(|v| LevelFilter::from_str(v.trim()).ok())
        .unwrap_or(match verbose {
            0 => LevelFilter::WARN,
            1 => LevelFilter::INFO,
            2 => LevelFilter::DEBUG,
            _ => LevelFilter::TRACE,
        });
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(cli.verbose);
    let code = match cli.command {
        None | Some(Cmd::Serve) => run_daemon(&cli),
        Some(Cmd::Credential { ref action }) => run_credential(&cli, action),
    };
    ExitCode::from(code)
}

fn run_daemon(cli: &Cli) -> u8 {
    let cfg = match config::load(cli.config.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            error!("config: {e}");
            return EXIT_INVALID;
        }
    };
    let path = cli.socket.clone().or_else(default_socket_path);
    // Bind on the main thread before the runtime exists.
    let bound = match server::bind_or_inherit(path.as_deref()) {
        Ok(b) => b,
        Err(e) => {
            error!("listen: {e}");
            return if e.kind() == std::io::ErrorKind::NotFound {
                EXIT_UNAVAILABLE
            } else {
                EXIT_INTERNAL
            };
        }
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            error!("runtime: {e}");
            return EXIT_INTERNAL;
        }
    };
    let opts = ServerOptions {
        idle_exit: (cli.idle_exit_secs > 0).then(|| Duration::from_secs(cli.idle_exit_secs)),
        ..ServerOptions::default()
    };
    info!(
        "serving socket={} activated={} llm_ready={} idle_exit={:?}",
        path.as_deref()
            .map_or("<inherited>".into(), |p| p.display().to_string()),
        !bound.owns_socket,
        cfg.llm.is_ready(),
        opts.idle_exit
    );
    let owns = bound.owns_socket;
    let result = rt.block_on(async move {
        let listener = server::into_tokio(bound.listener)?;
        let backend = Arc::new(LlmBackend::new(cfg.llm, cfg.continuation));
        server::serve(listener, backend, opts, shutdown_signal()).await
    });
    if let Some(path) = &path {
        server::cleanup_socket(path, owns);
    }
    match result {
        Ok(reason) => {
            info!("exit: {reason:?}");
            EXIT_OK
        }
        Err(e) => {
            error!("server: {e}");
            EXIT_INTERNAL
        }
    }
}

async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let (Ok(mut term), Ok(mut int)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

fn run_credential(cli: &Cli, action: &CredAction) -> u8 {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("auritype-cloud-helper: runtime: {e}");
            return EXIT_INTERNAL;
        }
    };
    let result: Result<Option<&'static str>, CmdError> = rt.block_on(async {
        match action {
            CredAction::Store { provider } => credential::store(provider, std::io::stdin().lock())
                .await
                .map(|()| None),
            CredAction::Delete { provider } => credential::delete(provider).await.map(|()| None),
            CredAction::Status { provider } => {
                let state = credential::status(provider).await?;
                let word = credential::state_word(state);
                if matches!(state, auri_cloud_ai::CredentialState::Locked) {
                    println!("{word}");
                    return Err(CmdError::Credential(auri_cloud_ai::CredentialError::Locked));
                }
                Ok(Some(word))
            }
            CredAction::MigrateLegacy { config_path } => {
                let path = config_path
                    .clone()
                    .or_else(|| cli.config.clone())
                    .unwrap_or_else(|| auri_config::ProfilePaths::discover().config_file);
                credential::migrate_legacy(&path)
                    .await
                    .map(|m| Some(m.word()))
            }
        }
    });
    match result {
        Ok(word) => {
            if let Some(w) = word {
                println!("{w}");
                let _ = std::io::stdout().flush();
            }
            EXIT_OK
        }
        Err(e) => {
            // Never print provider diagnostics or secrets: the error text is generic.
            eprintln!("auritype-cloud-helper: {e}");
            e.exit_code()
        }
    }
}
