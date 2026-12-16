//! Daemon-side client: reverse `RegisterBridge` call and the
//! `DomainBlocked` subscription feeding the extension stdout queue.
//!
//! Registration is the plugin mirror inverted: the daemon builds its
//! proxy from the caller's sender name and authenticates via
//! `GetConnectionUnixUser`, so no uid is ever sent from here.

use std::future::Future;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::time::Duration;

use futures::{Stream, StreamExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use wellbeing_core::{BlockedDomainEntry, DomainBlockedSignal, Uid};
use zbus::Connection;

use crate::extension_msg::{BlockedDomainsSyncMessage, DomainBlockedMessage};

/// Bound on one `GetBlockedDomains` snapshot fetch. Matches the 5s
/// proxy-build timeout the GUI uses for its daemon proxy
/// (`crates/gui/src/dbus/bus.rs`).
pub const SNAPSHOT_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// A request for the forwarding task to fetch and send a fresh
/// snapshot, delivered over the channel stored in `LinkState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotRequest {
    Fetch,
}

/// Failures talking to the daemon Controller interface.
#[derive(Debug, thiserror::Error)]
pub enum DaemonClientError {
    #[error("daemon proxy construction failed")]
    Proxy(#[source] zbus::Error),
    #[error("RegisterBridge call failed")]
    Register(#[source] zbus::Error),
    #[error("DomainBlocked subscription failed")]
    Subscribe(#[source] zbus::Error),
    #[error("GetBlockedDomains call failed")]
    Snapshot(#[source] zbus::Error),
    #[error("GetBlockedDomains timed out")]
    SnapshotTimeout(#[source] tokio::time::error::Elapsed),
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

    /// Caller-scoped snapshot of currently blocked domains; the
    /// daemon is the sole truth for the extension's blocked set.
    async fn get_blocked_domains(&self) -> zbus::Result<Vec<BlockedDomainEntry>>;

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

/// This process's uid from `/proc/self`, or `None` when it cannot be
/// read. No `unsafe`: `MetadataExt::uid` on the symlink target's
/// metadata gives the real uid of the process directory entry.
fn own_uid() -> Option<Uid> {
    std::fs::metadata("/proc/self")
        .ok()
        .map(|metadata| Uid(metadata.uid()))
}

/// Whether a signal belongs to this bridge. The daemon broadcasts
/// `DomainBlocked` unfiltered while `GetBlockedDomains` is
/// caller-scoped, so signals for other uids must not reach the
/// extension. When the own uid is unknown (`None`) every signal is
/// forwarded: the session-bus path is proven with a single user, and
/// dropping everything on a lookup failure would break it — the
/// tradeoff is a possible stray frame on a multi-user system bus.
fn should_forward_signal(signal_uid: Uid, own_uid: Option<Uid>) -> bool {
    match own_uid {
        Some(own) => signal_uid == own,
        None => true,
    }
}

/// Serialize one signal as an outbound JSON frame text.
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

/// Fetch the daemon's blocked-domain snapshot on `conn`. The whole
/// fetch — proxy build plus method call — runs under the snapshot
/// timeout, so the bound covers everything after the request.
async fn fetch_blocked_domains(
    conn: &Connection,
) -> Result<Vec<BlockedDomainEntry>, DaemonClientError> {
    tokio::time::timeout(SNAPSHOT_FETCH_TIMEOUT, fetch_blocked_domains_inner(conn))
        .await
        .map_err(DaemonClientError::SnapshotTimeout)?
}

async fn fetch_blocked_domains_inner(
    conn: &Connection,
) -> Result<Vec<BlockedDomainEntry>, DaemonClientError> {
    let proxy = DaemonControllerProxy::builder(conn)
        .build()
        .await
        .map_err(DaemonClientError::Proxy)?;
    proxy
        .get_blocked_domains()
        .await
        .map_err(DaemonClientError::Snapshot)
}

/// Serialize a snapshot as an outbound JSON frame text.
fn snapshot_frame(entries: &[BlockedDomainEntry]) -> Option<String> {
    match BlockedDomainsSyncMessage::from_entries(entries).to_json() {
        Ok(text) => Some(text),
        Err(e) => {
            warn!(error = %e, "blocked_domains_sync serialization failed; dropping");
            None
        }
    }
}

/// Enqueue one fetched snapshot. A fetch error sends NOTHING — never
/// an empty frame, which the extension would read as "clear all".
async fn enqueue_snapshot(
    outbound: &mpsc::Sender<String>,
    result: Result<Vec<BlockedDomainEntry>, DaemonClientError>,
) {
    let entries = match result {
        Ok(entries) => entries,
        Err(e) => {
            warn!(error = %e, "blocked-domains snapshot fetch failed; sending nothing");
            return;
        }
    };
    let Some(text) = snapshot_frame(&entries) else {
        return;
    };
    if outbound.send(text).await.is_err() {
        warn!("outbound frame queue closed; snapshot forwarding stopped");
    }
}

/// Spawn the `DomainBlocked` forwarding task for one connection.
/// Frames are queued to the single stdout writer; a closed queue
/// (writer gone) ends the task. The task is the single owner of both
/// signal forwarding and snapshot fetch+send on its connection:
/// while a fetch is in flight the signal stream is not polled, so
/// buffered signals are enqueued after the snapshot — a stale
/// snapshot can never be enqueued after a newer signal.
pub async fn subscribe_domain_blocked(
    conn: Connection,
    outbound: mpsc::Sender<String>,
    sync_rx: mpsc::Receiver<SnapshotRequest>,
    token: CancellationToken,
) -> Result<JoinHandle<()>, DaemonClientError> {
    let proxy = DaemonControllerProxy::builder(&conn)
        .build()
        .await
        .map_err(DaemonClientError::Proxy)?;
    let stream = proxy
        .receive_domain_blocked()
        .await
        .map_err(DaemonClientError::Subscribe)?;
    // The generated args struct drops its unnamed payload parameter,
    // so decode the struct body directly (the daemon emits one
    // `(usby)` struct); undecodable messages drop with a warning.
    let signals = stream.filter_map(|message| {
        futures::future::ready(
            match message
                .message()
                .body()
                .deserialize_unchecked::<DomainBlockedSignal>()
            {
                Ok(signal) => Some(signal),
                Err(e) => {
                    warn!(error = %e, "DomainBlocked body failed to deserialize");
                    None
                }
            },
        )
    });
    let own = own_uid();
    if own.is_none() {
        warn!("own uid lookup failed; forwarding DomainBlocked signals unfiltered");
    }
    let fetch_conn = conn.clone();
    let fetch = move || {
        let fetch_conn = fetch_conn.clone();
        async move { fetch_blocked_domains(&fetch_conn).await }
    };
    Ok(tokio::spawn(async move {
        forwarding_loop(signals, sync_rx, fetch, Arc::new(outbound), token, own).await;
    }))
}

#[allow(
    clippy::too_many_arguments,
    reason = "forwarder context is threaded explicitly; a config struct would hide the wiring"
)]
async fn forwarding_loop<S, F, Fut>(
    mut signals: S,
    mut sync_rx: mpsc::Receiver<SnapshotRequest>,
    mut fetch: F,
    outbound: Arc<mpsc::Sender<String>>,
    token: CancellationToken,
    own: Option<Uid>,
) where
    S: Stream<Item = DomainBlockedSignal> + Unpin,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Vec<BlockedDomainEntry>, DaemonClientError>>,
{
    let mut sync_open = true;
    loop {
        tokio::select! {
            _ = token.cancelled() => break,
            request = sync_rx.recv(), if sync_open => {
                match request {
                    Some(SnapshotRequest::Fetch) => {
                        // Awaiting the fetch here is the serialization
                        // point: signals buffer in the stream meanwhile
                        // and are forwarded after the snapshot.
                        enqueue_snapshot(&outbound, fetch().await).await;
                    }
                    None => sync_open = false,
                }
            }
            next = signals.next() => {
                let Some(signal) = next else { break };
                if should_forward_signal(signal.uid, own) {
                    forward_one(&signal, &outbound).await;
                }
            }
        }
    }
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
    use super::*;
    use wellbeing_core::{BlockReason, DomainPattern, PolicyId};

    fn entry(domain: &str, reason: BlockReason) -> BlockedDomainEntry {
        BlockedDomainEntry {
            domain: DomainPattern::new(domain).expect("valid domain"),
            policy_id: PolicyId(1),
            reason,
            blocked_since: 0,
        }
    }

    fn signal(domain: &str, blocked: bool) -> DomainBlockedSignal {
        DomainBlockedSignal {
            uid: Uid(1000),
            domain: DomainPattern::new(domain).expect("valid domain"),
            blocked,
            reason: BlockReason::DomainBlock,
        }
    }

    #[test]
    fn uid_filter_keeps_own_and_drops_other_uids() {
        // Given the bridge runs as uid 1000 and a signal for uid 1001.
        // Then only the own-uid signal is forwarded; unknown own uid
        // forwards everything (session-bus fallback, see fn docs).
        assert!(should_forward_signal(Uid(1000), Some(Uid(1000))));
        assert!(!should_forward_signal(Uid(1001), Some(Uid(1000))));
        assert!(should_forward_signal(Uid(1001), None));
    }

    #[tokio::test]
    async fn snapshot_fetch_error_sends_nothing() {
        // Given a failed fetch and an open outbound queue.
        let (outbound, mut frames) = mpsc::channel(4);
        let error = DaemonClientError::Snapshot(zbus::Error::Failure("daemon gone".to_owned()));

        // When the snapshot result is enqueued, Then no frame is sent
        // (never an empty frame on error).
        enqueue_snapshot(&outbound, Err(error)).await;
        assert!(frames.try_recv().is_err());
    }

    #[tokio::test]
    async fn stale_snapshot_is_enqueued_before_newer_signal() {
        // Given a fetch that completes late with a stale blocked
        // snapshot, and a removal signal arriving during the fetch.
        let stale = vec![entry("example.com", BlockReason::DomainBlock)];
        let fetch = {
            let stale = stale.clone();
            move || {
                let stale = stale.clone();
                async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Ok(stale)
                }
            }
        };
        let removal = signal("example.com", false);
        let signals = Box::pin(futures::stream::once(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            removal
        }));
        let (sync_tx, sync_rx) = mpsc::channel(1);
        let (outbound, mut frames) = mpsc::channel(4);
        let loop_task = tokio::spawn(forwarding_loop(
            signals,
            sync_rx,
            fetch,
            Arc::new(outbound),
            CancellationToken::new(),
            Some(Uid(1000)),
        ));
        sync_tx
            .send(SnapshotRequest::Fetch)
            .await
            .expect("sync channel open");
        loop_task.await.expect("forwarding loop ends with stream");

        // Then the snapshot frame precedes the removal frame, so the
        // final applied state is unblocked.
        assert_eq!(
            frames.try_recv().expect("snapshot frame first"),
            r#"{"type":"blocked_domains_sync","domains":[{"domain":"example.com","reason":4}]}"#
        );
        assert_eq!(
            frames.try_recv().expect("removal frame second"),
            r#"{"type":"domain_blocked","domain":"example.com","blocked":false,"reason":4}"#
        );
    }

    #[tokio::test]
    async fn fetch_error_sends_nothing_and_signal_still_forwards() {
        // Given a failing fetch and a signal queued behind it.
        let fetch = || async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Err(DaemonClientError::Snapshot(zbus::Error::Failure(
                "daemon gone".to_owned(),
            )))
        };
        let addition = signal("example.com", true);
        let signals = Box::pin(futures::stream::once(futures::future::ready(addition)));
        let (sync_tx, sync_rx) = mpsc::channel(1);
        let (outbound, mut frames) = mpsc::channel(4);
        let loop_task = tokio::spawn(forwarding_loop(
            signals,
            sync_rx,
            fetch,
            Arc::new(outbound),
            CancellationToken::new(),
            Some(Uid(1000)),
        ));
        sync_tx
            .send(SnapshotRequest::Fetch)
            .await
            .expect("sync channel open");
        loop_task.await.expect("forwarding loop ends with stream");

        // Then the only frame is the signal — no snapshot frame.
        assert_eq!(
            frames.try_recv().expect("signal frame"),
            r#"{"type":"domain_blocked","domain":"example.com","blocked":true,"reason":4}"#
        );
        assert!(frames.try_recv().is_err());
    }
}
