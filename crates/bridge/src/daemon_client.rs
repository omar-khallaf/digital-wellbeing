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

use crate::bridge_server::LinkState;
use crate::extension_msg::DomainBlockedMessage;

/// Failures talking to the daemon Controller interface.
#[derive(Debug, thiserror::Error)]
pub enum DaemonClientError {
    #[error("daemon proxy construction failed")]
    Proxy(#[source] zbus::Error),
    #[error("RegisterBridge call failed")]
    Register(#[source] zbus::Error),
    #[error("PingBridge call failed")]
    Ping(#[source] zbus::Error),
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

    /// Liveness ping: the daemon stamps its registry liveness entry
    /// only (tracked-domain confirmation is focus state and stays
    /// untouched), so it never needs to probe back into this process
    /// to learn it is alive. The reply is the wedge signal: `true`
    /// iff this sender is registered or its uid has a registered
    /// bridge; `false` means this bridge was unregistered daemon-side
    /// and must re-register. An old daemon answering `()` fails the
    /// `bool` decode and surfaces as a call failure, never a wedge.
    async fn ping_bridge(&self) -> zbus::Result<bool>;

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

/// Cadence of the registered-bridge liveness ping: once a minute,
/// well inside the daemon's 5-minute tracked-domain trust window.
pub const PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Ping the daemon on `conn` (`PingBridge`); the reply is the wedge
/// signal (see the proxy doc).
pub async fn ping_with_daemon(conn: &Connection) -> Result<bool, DaemonClientError> {
    let proxy = DaemonControllerProxy::builder(conn)
        .build()
        .await
        .map_err(DaemonClientError::Proxy)?;
    proxy.ping_bridge().await.map_err(DaemonClientError::Ping)
}

/// Result of one gated ping attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PingOutcome {
    /// The ping was handed to the selected connection.
    Sent,
    /// Registration has not completed; no call was attempted.
    NotRegistered,
    /// No daemon bus is selected/opened; no call was attempted.
    NoDaemonBus,
    /// The call failed; the watcher/registration state machine owns
    /// daemon-loss handling, so the timer only logs it.
    Failed,
    /// The daemon replied `false`: this bridge is not registered
    /// daemon-side (wedged), despite its local gate. The ping loop
    /// clears the gate and re-registers.
    DaemonReportsUnregistered,
}

/// One ping tick: while registered, call `PingBridge` on the
/// selected connection. Liveness is registration-level, so this
/// runs whether or not a domain is currently focused.
pub async fn ping_daemon_once(link: &LinkState) -> PingOutcome {
    if !link.is_registered() {
        return PingOutcome::NotRegistered;
    }
    let Some(kind) = link.selected() else {
        return PingOutcome::NoDaemonBus;
    };
    let Some(conn) = link.connection_for(kind) else {
        return PingOutcome::NoDaemonBus;
    };
    match ping_with_daemon(&conn).await {
        Ok(true) => PingOutcome::Sent,
        Ok(false) => {
            warn!(
                ?kind,
                "PingBridge reply false; daemon reports this bridge unregistered"
            );
            PingOutcome::DaemonReportsUnregistered
        }
        Err(e) => {
            warn!(?kind, error = %e, "PingBridge failed");
            PingOutcome::Failed
        }
    }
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

#[cfg(test)]
mod tests {
    use std::io::BufRead;
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use wellbeing_core::dbus_constants::{DAEMON_BUS_NAME, DAEMON_OBJECT_PATH};
    use zbus::Connection;

    use super::*;
    use crate::bridge_server::LinkState;
    use crate::bus_resolution::BusKind;

    /// A spawned private bus daemon, killed on drop.
    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Spawn a throwaway `dbus-daemon` session bus, or `None` when
    /// unavailable (live-bus tests skip with a message then).
    fn spawn_private_bus() -> Option<(String, ChildGuard)> {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--print-address=1", "--nofork"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut stdout = std::io::BufReader::new(child.stdout.take()?);
        let mut address = String::new();
        stdout.read_line(&mut address).ok()?;
        let address = address.trim().to_owned();
        if address.is_empty() {
            return None;
        }
        Some((address, ChildGuard(child)))
    }

    async fn connect_at(address: &str) -> Connection {
        zbus::connection::Builder::address(address)
            .expect("address builder")
            .build()
            .await
            .expect("connect to private bus")
    }

    /// Fake daemon Controller counting `PingBridge` calls.
    struct FakeController {
        pings: Arc<AtomicUsize>,
        reply: bool,
    }

    #[zbus::interface(name = "org.wellbeing.v1.Controller")]
    impl FakeController {
        async fn ping_bridge(&self) -> bool {
            self.pings.fetch_add(1, Ordering::SeqCst);
            self.reply
        }
    }

    async fn serve_fake_controller(
        address: &str,
        pings: Arc<AtomicUsize>,
        reply: bool,
    ) -> Connection {
        let conn = connect_at(address).await;
        conn.object_server()
            .at(DAEMON_OBJECT_PATH, FakeController { pings, reply })
            .await
            .expect("serve fake controller");
        conn.request_name(DAEMON_BUS_NAME)
            .await
            .expect("own controller name");
        conn
    }

    fn registered_link(conn: Connection) -> Arc<LinkState> {
        let link = Arc::new(LinkState::new());
        link.set_session_connection(Some(conn));
        link.set_selected(Some(BusKind::Session));
        link.set_registered(true);
        link
    }

    #[tokio::test]
    async fn ping_once_unregistered_skips_call() {
        // Given a link that never completed registration.
        let link = LinkState::new();

        // When a ping tick runs, then no call is attempted.
        assert_eq!(ping_daemon_once(&link).await, PingOutcome::NotRegistered);
    }

    #[tokio::test]
    async fn ping_once_registered_without_selected_bus_is_no_bus() {
        // Given a registered link with no daemon bus selected.
        let link = LinkState::new();
        link.set_registered(true);

        assert_eq!(ping_daemon_once(&link).await, PingOutcome::NoDaemonBus);
    }

    #[tokio::test]
    async fn ping_once_registered_sends_ping_bridge_call() {
        let Some((address, _bus)) = spawn_private_bus() else {
            eprintln!(
                "skipping ping_once_registered_sends_ping_bridge_call: dbus-daemon not available"
            );
            return;
        };
        let pings = Arc::new(AtomicUsize::new(0));
        let _daemon = serve_fake_controller(&address, pings.clone(), true).await;
        let conn = connect_at(&address).await;
        let link = registered_link(conn);

        // Given a daemon replying true, When a ping tick runs, then
        // exactly one PingBridge call lands and the outcome is Sent.
        let outcome = tokio::time::timeout(Duration::from_secs(5), ping_daemon_once(&link))
            .await
            .expect("ping completes within timeout");
        assert_eq!(outcome, PingOutcome::Sent);
        assert_eq!(pings.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn ping_once_registered_false_reply_is_daemon_reports_unregistered() {
        let Some((address, _bus)) = spawn_private_bus() else {
            eprintln!(
                "skipping ping_once_registered_false_reply_is_daemon_reports_unregistered: dbus-daemon not available"
            );
            return;
        };
        let pings = Arc::new(AtomicUsize::new(0));
        let _daemon = serve_fake_controller(&address, pings.clone(), false).await;
        let conn = connect_at(&address).await;
        let link = registered_link(conn);

        // Given a daemon replying false, When a ping tick runs, then
        // the distinct unregistered outcome is reported (the ping
        // loop re-registers on it) after exactly one call.
        let outcome = tokio::time::timeout(Duration::from_secs(5), ping_daemon_once(&link))
            .await
            .expect("ping completes within timeout");
        assert_eq!(outcome, PingOutcome::DaemonReportsUnregistered);
        assert_eq!(pings.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn ping_once_failure_is_reported_not_panicked() {
        let Some((address, _bus)) = spawn_private_bus() else {
            eprintln!(
                "skipping ping_once_failure_is_reported_not_panicked: dbus-daemon not available"
            );
            return;
        };
        // No Controller is served on this bus: the call must fail as a
        // typed outcome the timer logs, never a panic.
        let conn = connect_at(&address).await;
        let link = registered_link(conn);

        let outcome = tokio::time::timeout(Duration::from_secs(5), ping_daemon_once(&link))
            .await
            .expect("ping completes within timeout");
        assert_eq!(outcome, PingOutcome::Failed);
    }
}
