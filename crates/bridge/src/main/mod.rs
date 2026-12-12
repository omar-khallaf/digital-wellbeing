//! wellbeing-bridge binary wiring.
//!
//! Dispatch (argv shape → mode):
//! - no arguments → print long help to stdout, exit 0 (a bare
//!   terminal run never starts the server).
//! - argv[0] basename `wellbeing-bridge-serve` → serve mode,
//!   regardless of following arguments, unless argv[1] is an
//!   explicit `serve`/`install` subcommand (explicit wins, so
//!   `wellbeing-bridge-serve install …` installs) or a top-level
//!   `-h`/`--help`/`--version` flag (those stay top-level).
//! - argv[1] `serve` → native-messaging server mode (an optional
//!   browser origin positional is consumed and logged).
//! - argv[1] `install` → per-user manifest installer.
//! - `--help`/`-h`/`help`/`--version` → clap handling, exit 0.
//! - anything else (unknown subcommand or flag, including a bare
//!   binary spawned with only a `chrome-extension://` origin) →
//!   clap error, exit 2. Manifests must point at the bridge command
//!   browsers launch; there is no origin-argument auto-serve.
//!
//! Server mode: browser-spawned native-messaging host — stdin
//! frames in, stdout frames out, every log line to stderr. Stdin
//! EOF (browser closed the port) cancels the shared token and the
//! process exits 0. Single-instance semantics (Q10, OPEN-7
//! default): no lockfile — the browser guarantees one spawn per
//! profile connection and the daemon's replace-on-register is the
//! arbiter if two browsers race.

use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use wellbeing_bridge::bridge_server::{LinkState, apply_extension_message};
use wellbeing_bridge::bus_resolution;
use wellbeing_bridge::daemon_client;
use wellbeing_bridge::focused::SharedFocusedState;
use wellbeing_bridge::install::InstallArgs;
use wellbeing_bridge::native_messaging::{read_message_text, write_message_text};

const SERVE_ARGV0_BASENAME: &str = "wellbeing-bridge-serve";

/// Browser bridge for Digital Wellbeing: you run `install` yourself;
/// browsers start `serve` automatically.
///
/// Connects the Digital Wellbeing browser extension to the daemon,
/// relaying browser usage data. You run only `install`, once, to set
/// up your browser. Browsers start `serve` automatically whenever
/// they connect — also under the `wellbeing-bridge-serve` name — so
/// you normally never run `serve` yourself. Running with no
/// arguments prints this help and exits.
#[derive(Parser)]
#[command(
    name = "wellbeing-bridge",
    version,
    propagate_version = true,
    about = "Browser bridge for Digital Wellbeing: you run `install` yourself; \
        browsers start `serve` automatically",
    long_about = "Connects the Digital Wellbeing browser extension \
        to the daemon, relaying browser usage data.\n\n\
        You run only `install`, once, to set up your browser. Browsers \
        start `serve` automatically whenever they connect — also under \
        the `wellbeing-bridge-serve` name — so you normally never run \
        `serve` yourself.\n\n\
        Running with no arguments prints this help and exits."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Mode>,
}

/// Shown after the long `install` help (`install --help` only).
const INSTALL_EXAMPLES: &str = "\
Examples:
  # Chrome + Firefox — the default, just run:
  wellbeing-bridge install

  # Native Brave (not Flatpak):
  wellbeing-bridge install --brave

  # A browser that runs as a Flatpak. APP_ID is the flatpak
  # app id; find it with: flatpak list
  wellbeing-bridge install --flatpak com.brave.Browser

  # Only if auto-detection fails, say where the extension is:
  wellbeing-bridge install --extension-dir /path/to/built/extension

Good to know:
  - The extension build for your browser is matched automatically;
    there is nothing to choose.
  - The extension location is auto-detected (packaged install or
    dev build); the location flags are overrides only.
  - Run as your normal user; this refuses to run as root.";

#[derive(Subcommand)]
enum Mode {
    /// Browsers start this automatically; you normally never run it.
    ///
    /// Runs the connection between your browser and the daemon.
    /// Browsers launch it as `wellbeing-bridge serve` or under the
    /// `wellbeing-bridge-serve` name. Spawning the bare binary with
    /// only a browser origin argument is an error.
    Serve(ServeArgs),
    /// Set up your browser to talk to Digital Wellbeing.
    ///
    /// Writes the browser manifests for Chrome/Chromium, Firefox,
    /// Brave, or a Flatpak browser, pointing them at the bridge
    /// command browsers launch. Optionally also adds the GUI to
    /// your app menu.
    ///
    /// With no browser flag, Chrome + Firefox are set up. Run this
    /// as your normal user; it refuses to run as root.
    #[command(after_long_help = INSTALL_EXAMPLES)]
    Install(InstallArgs),
}

#[derive(clap::Args, Debug)]
struct ServeArgs {
    /// Internal browser origin argument, consumed and logged only.
    #[arg(hide = true)]
    origin: Option<String>,
}

fn print_long_help() {
    let help = Cli::command().disable_colored_help(true).render_long_help();
    println!("{help}");
}

fn argv0_is_serve_name(argv0: &OsString) -> bool {
    Path::new(argv0)
        .file_name()
        .is_some_and(|name| name == SERVE_ARGV0_BASENAME)
}

fn main() -> ExitCode {
    let mut argv: Vec<OsString> = std::env::args_os().collect();
    let first_arg = argv.get(1).map(|arg| arg.to_string_lossy().into_owned());
    let explicit_subcommand = matches!(first_arg.as_deref(), Some("serve" | "install"));
    // Top-level help/version flags stay top-level even through the
    // serve-named entry point.
    let top_level_flag = matches!(first_arg.as_deref(), Some("-h" | "--help" | "--version"));
    let argv0_serve = argv.first().is_some_and(argv0_is_serve_name);

    // Bare terminal run: help, never the server. The serve-named
    // entry point is exempt — a browser spawn through the symlink
    // carries no arguments and must serve.
    if argv.len() < 2 && !argv0_serve {
        print_long_help();
        return ExitCode::SUCCESS;
    }
    if argv0_serve && !explicit_subcommand && !top_level_flag {
        argv.insert(1, OsString::from("serve"));
    }

    let cli = match Cli::try_parse_from(&argv) {
        Ok(cli) => cli,
        Err(error) => {
            let _ = error.print();
            return ExitCode::from(u8::try_from(error.exit_code()).unwrap_or(2));
        }
    };

    match cli.command {
        Some(Mode::Serve(args)) => run_server(args.origin.as_deref()),
        Some(Mode::Install(args)) => match wellbeing_bridge::install::run(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("wellbeing-bridge install: error: {error}");
                ExitCode::from(1)
            }
        },
        None => {
            print_long_help();
            ExitCode::SUCCESS
        }
    }
}

fn run_server(origin: Option<&str>) -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("wellbeing-bridge: failed to start runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(server_main(origin)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("wellbeing-bridge: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn server_main(origin: Option<&str>) -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "wellbeing_bridge=info,warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    if let Some(origin) = origin {
        info!(origin = %origin, "native-messaging origin argument");
    }

    let token = CancellationToken::new();
    let focused = SharedFocusedState::new();
    let link = Arc::new(LinkState::new());
    let (outbound_tx, outbound_rx) = mpsc::channel::<String>(32);

    let bus_task = tokio::spawn(bus_resolution::run(
        link.clone(),
        focused.clone(),
        outbound_tx.clone(),
        token.clone(),
    ));
    let writer_task = tokio::spawn(run_stdout_writer(outbound_rx, token.clone()));
    let ping_task = tokio::spawn(run_bridge_ping(
        link.clone(),
        focused.clone(),
        outbound_tx.clone(),
        token.clone(),
    ));
    let reader_task = tokio::spawn(run_stdin_reader(focused, link, token.clone()));

    info!("wellbeing-bridge started");
    token.cancelled().await;
    info!("shutdown requested; draining tasks");

    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), reader_task).await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), bus_task).await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), writer_task).await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), ping_task).await;
    info!("wellbeing-bridge exited");
    Ok(())
}

/// Liveness timer: while registered, ping the daemon every
/// [`daemon_client::PING_INTERVAL`] on the selected bus. The ping is
/// bridge-initiated, so daemon liveness never depends on a
/// daemon-to-bridge probe reaching this process. Failures are logged
/// inside the tick; the watcher owns daemon-loss handling. A `false`
/// reply is the wedge signal the watcher cannot see (daemon-side
/// unregistration while this unique name survived): clear the gate
/// and re-register on the selected bus, which also resync-re-emits
/// the focused domain. Racing a watcher re-register is harmless —
/// daemon registration is replace-by-instance idempotent.
async fn run_bridge_ping(
    link: Arc<LinkState>,
    focused: SharedFocusedState,
    outbound_tx: mpsc::Sender<String>,
    token: CancellationToken,
) {
    let mut interval = tokio::time::interval(daemon_client::PING_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = token.cancelled() => {
                info!("bridge ping: shutting down");
                break;
            }
            _ = interval.tick() => {
                match daemon_client::ping_daemon_once(&link).await {
                    daemon_client::PingOutcome::DaemonReportsUnregistered => {
                        link.set_registered(false);
                        bus_resolution::re_register_on_selected(&link, &focused, &outbound_tx)
                            .await;
                    }
                    daemon_client::PingOutcome::Sent
                    | daemon_client::PingOutcome::NotRegistered
                    | daemon_client::PingOutcome::NoDaemonBus
                    | daemon_client::PingOutcome::Failed => {}
                }
            }
        }
    }
}

/// Sole owner of stdout: frames out, in queue order.
async fn run_stdout_writer(mut outbound_rx: mpsc::Receiver<String>, token: CancellationToken) {
    let mut stdout = tokio::io::stdout();
    loop {
        tokio::select! {
            _ = token.cancelled() => {
                info!("stdout writer: shutting down");
                break;
            }
            next = outbound_rx.recv() => {
                let Some(text) = next else { break };
                if let Err(e) = write_message_text(&mut stdout, &text).await {
                    warn!(error = %e, "stdout frame write failed; exiting writer");
                    break;
                }
            }
        }
    }
}

/// Sole owner of stdin: frames in, translated 1:1. EOF cancels the
/// token (exit 0); a framing error desynchronizes the stream, so it
/// also cancels rather than guessing at resynchronization. Schema
/// errors drop the one message and keep the port alive.
async fn run_stdin_reader(
    focused: SharedFocusedState,
    link: Arc<LinkState>,
    token: CancellationToken,
) {
    let mut stdin = tokio::io::stdin();
    loop {
        match read_message_text(&mut stdin).await {
            Ok(None) => {
                info!("stdin EOF: browser closed the port");
                token.cancel();
                break;
            }
            Ok(Some(text)) => {
                if let Err(e) = apply_extension_message(&text, &focused, &link).await {
                    warn!(error = %e, "extension message dropped");
                }
            }
            Err(e) => {
                warn!(error = %e, "native messaging framing failed; exiting");
                token.cancel();
                break;
            }
        }
    }
}
