//! wellbeing-bridge binary wiring.
//!
//! Browser-spawned native-messaging host: stdin frames in, stdout
//! frames out, every log line to stderr. Stdin EOF (browser closed
//! the port) cancels the shared token and the process exits 0.
//! Single-instance semantics (Q10, OPEN-7 default): no lockfile —
//! the browser guarantees one spawn per profile connection and the
//! daemon's replace-on-register is the arbiter if two browsers race.

use std::sync::Arc;

use anyhow::Result;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use wellbeing_bridge::bridge_server::{LinkState, apply_extension_message};
use wellbeing_bridge::bus_resolution;
use wellbeing_bridge::daemon_client;
use wellbeing_bridge::focused::SharedFocusedState;
use wellbeing_bridge::native_messaging::{read_message_text, write_message_text};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "wellbeing_bridge=info,warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();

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
    let ping_task = tokio::spawn(run_bridge_ping(link.clone(), token.clone()));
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
/// inside the tick; the watcher owns daemon-loss handling.
async fn run_bridge_ping(link: Arc<LinkState>, token: CancellationToken) {
    let mut interval = tokio::time::interval(daemon_client::PING_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = token.cancelled() => {
                info!("bridge ping: shutting down");
                break;
            }
            _ = interval.tick() => {
                daemon_client::ping_daemon_once(&link).await;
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
