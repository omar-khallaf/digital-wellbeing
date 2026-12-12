//! Daemon-side client: reverse `RegisterBridge` call and the
//! `DomainBlocked` subscription feeding the extension stdout queue.
//!
//! Registration is the plugin mirror inverted: the daemon builds its
//! proxy from the caller's sender name and authenticates via
//! `GetConnectionUnixUser`, so no uid is ever sent from here.

use std::sync::Arc;

use futures::StreamExt;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use wellbeing_core::DomainBlockedSignal;
use zbus::Connection;

use crate::extension_msg::DomainBlockedMessage;

/// Failures talking to the daemon Controller interface.
#[derive(Debug, thiserror::Error)]
pub enum DaemonClientError {
    #[error("daemon proxy construction failed")]
    Proxy(#[source] zbus::Error),
    #[error("RegisterBridge call failed")]
    Register(#[source] zbus::Error),
    #[error("DomainBlocked subscription failed")]
    Subscribe(#[source] zbus::Error),
}

#[zbus::proxy(
    interface = "org.wellbeing.v1.Controller",
    default_service = "org.wellbeing.v1.Controller",
    default_path = "/org/wellbeing/Controller"
)]
trait DaemonController {
    /// Reverse registration: the daemon proxies back to this
    /// process's `org.wellbeing.v1.Bridge` object on this connection.
    async fn register_bridge(&self) -> zbus::Result<()>;

    #[zbus(signal)]
    fn domain_blocked(&self) -> zbus::Result<DomainBlockedSignal>;
}

/// Reverse-register this bridge with the daemon on `conn`.
pub async fn register_with_daemon(conn: &Connection) -> Result<(), DaemonClientError> {
    let proxy = DaemonControllerProxy::builder(conn)
        .build()
        .await
        .map_err(DaemonClientError::Proxy)?;
    proxy
        .register_bridge()
        .await
        .map_err(DaemonClientError::Register)
}

/// Forward one `DomainBlocked` signal as an outbound JSON frame text.
/// The plugin ignores the signal's uid (its per-user process is the
/// only subscriber on its bus); the bridge forwards every transition
/// it receives the same way.
fn outbound_frame(signal: &DomainBlockedSignal) -> Option<String> {
    let message = DomainBlockedMessage::new(&signal.domain, signal.blocked, signal.reason);
    match message.to_json() {
        Ok(text) => Some(text),
        Err(e) => {
            warn!(error = %e, "domain_blocked serialization failed; dropping");
            None
        }
    }
}

/// Spawn the `DomainBlocked` forwarding task for one connection.
/// Frames are queued to the single stdout writer; a closed queue
/// (writer gone) ends the task.
pub async fn subscribe_domain_blocked(
    conn: Connection,
    outbound: mpsc::Sender<String>,
    token: CancellationToken,
) -> Result<JoinHandle<()>, DaemonClientError> {
    let proxy = DaemonControllerProxy::builder(&conn)
        .build()
        .await
        .map_err(DaemonClientError::Proxy)?;
    let mut stream = proxy
        .receive_domain_blocked()
        .await
        .map_err(DaemonClientError::Subscribe)?;
    Ok(tokio::spawn(async move {
        let outbound = Arc::new(outbound);
        loop {
            tokio::select! {
                _ = token.cancelled() => break,
                next = stream.next() => {
                    let Some(message) = next else { break };
                    // The generated args struct drops its unnamed
                    // payload parameter, so decode the struct body
                    // directly (the daemon emits one `(usby)` struct).
                    match message.message().body().deserialize_unchecked::<DomainBlockedSignal>() {
                        Ok(signal) => forward_one(&signal, &outbound).await,
                        Err(e) => warn!(error = %e, "DomainBlocked body failed to deserialize"),
                    }
                }
            }
        }
    }))
}

async fn forward_one(signal: &DomainBlockedSignal, outbound: &Arc<mpsc::Sender<String>>) {
    let Some(text) = outbound_frame(signal) else {
        return;
    };
    if outbound.send(text).await.is_err() {
        warn!("outbound frame queue closed; DomainBlocked forwarding stopped");
    }
}
