//! Dual-bus resolution and daemon-presence watching (Q9), mirroring
//! the compositor plugin's `dbus_thread.cpp` bus-selection chain and
//! `NameOwnerChanged` arms exactly:
//!
//! 1. `NameHasOwner` on the system bus, 2. else on the session bus,
//!    3. else `StartServiceByName` + re-check on system, 4. else the
//!    same on session, 5. else degraded (native messaging keeps
//!    running, emitted events dropped with a warning — fail-open Q5).
//!
//! The transition and watcher decisions are pure functions unit-tested
//! without a bus; only the thin zbus drivers around them touch I/O.
//!
//! Bus-mode assumption (OPEN-3): the session-bus daemon path is the
//! proven one (the §7.1 harness registers against a session-mode
//! daemon). A system-bus daemon serving a per-user bridge is
//! best-effort UNVERIFIED — it depends on system-bus policy for
//! `org.wellbeing.v1.Controller` name ownership and authentication.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use wellbeing_core::dbus_constants::{BRIDGE_OBJECT_PATH, DAEMON_BUS_NAME};
use zbus::Connection;

use crate::bridge_server::{BridgeService, LinkState};
use crate::daemon_client;
use crate::extension_msg::BlockedDomainsSyncMessage;
use crate::focused::SharedFocusedState;

/// Which bus a connection belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusKind {
    System,
    Session,
}

/// One step of the 4-step bus-selection chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusSelectStep {
    CheckSys,
    CheckSess,
    ActivateSys,
    ReCheckSys,
    ActivateSess,
    ReCheckSess,
    Finished,
}

/// What the selection driver does after a step answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextAction {
    CheckSystem,
    CheckSession,
    ActivateSystem,
    ActivateSession,
    SelectSystem,
    SelectSession,
    Degraded,
    Idle,
}

/// Pure selection transition: `(step, found) -> (next_action, next_step)`.
/// `found` means "name has owner" on check steps and "activation
/// succeeded (result 1 or 2)" on activate steps.
pub fn transition(step: BusSelectStep, found: bool) -> (NextAction, BusSelectStep) {
    use BusSelectStep::*;
    use NextAction::*;
    match (step, found) {
        (CheckSys, true) => (SelectSystem, Finished),
        (CheckSys, false) => (CheckSession, CheckSess),
        (CheckSess, true) => (SelectSession, Finished),
        (CheckSess, false) => (ActivateSystem, ActivateSys),
        (ActivateSys, true) => (CheckSystem, ReCheckSys),
        (ActivateSys, false) => (ActivateSession, ActivateSess),
        (ReCheckSys, true) => (SelectSystem, Finished),
        (ReCheckSys, false) => (ActivateSession, ActivateSess),
        (ActivateSess, true) => (CheckSession, ReCheckSess),
        (ActivateSess, false) => (Degraded, Finished),
        (ReCheckSess, true) => (SelectSession, Finished),
        (ReCheckSess, false) => (Degraded, Finished),
        (Finished, _) => (Idle, Finished),
    }
}

/// How the daemon name's ownership changed on one bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerChange {
    Disappeared,
    Appeared,
    Restarted,
}

/// Classify raw `NameOwnerChanged` owners; both empty is noise.
pub fn classify_owner_change(old_owner: &str, new_owner: &str) -> Option<OwnerChange> {
    match (old_owner.is_empty(), new_owner.is_empty()) {
        (false, true) => Some(OwnerChange::Disappeared),
        (true, false) => Some(OwnerChange::Appeared),
        (false, false) => Some(OwnerChange::Restarted),
        (true, true) => None,
    }
}

/// What a watcher does with one classified change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatcherAction {
    /// Daemon gone: clear the gate, keep the bus pointer so a
    /// same-bus reappearance needs no resubscription.
    MarkUnregistered,
    /// Register now; subscribe only if the daemon's bus changed.
    Register { subscribe: bool },
    /// Same-bus restart: clear the gate, re-register, and never
    /// duplicate the still-valid `DomainBlocked` subscription.
    ReRegister,
    /// Already registered (appeared arm's early return).
    Ignore,
}

/// Pure watcher decision (all three arms + registration guards).
pub fn watcher_action(
    change: OwnerChange,
    registered: bool,
    source_is_selected: bool,
) -> WatcherAction {
    match change {
        OwnerChange::Disappeared => WatcherAction::MarkUnregistered,
        OwnerChange::Appeared if registered => WatcherAction::Ignore,
        OwnerChange::Appeared => WatcherAction::Register {
            subscribe: !source_is_selected,
        },
        OwnerChange::Restarted => WatcherAction::ReRegister,
    }
}

async fn name_has_owner(conn: Option<&Connection>) -> bool {
    use zbus::fdo::DBusProxy;
    use zbus::names::BusName;
    let Some(conn) = conn else { return false };
    let Ok(proxy) = DBusProxy::new(conn).await else {
        return false;
    };
    let Ok(name) = BusName::try_from(DAEMON_BUS_NAME) else {
        return false;
    };
    proxy.name_has_owner(name).await.unwrap_or(false)
}

async fn start_service_by_name(conn: Option<&Connection>) -> bool {
    use zbus::fdo::DBusProxy;
    use zbus::names::WellKnownName;
    let Some(conn) = conn else { return false };
    let Ok(proxy) = DBusProxy::new(conn).await else {
        return false;
    };
    let Ok(name) = WellKnownName::try_from(DAEMON_BUS_NAME) else {
        return false;
    };
    match proxy.start_service_by_name(name, 0).await {
        Ok(result) => result == 1 || result == 2,
        Err(_) => false,
    }
}

/// Drive the pure transition table against the live connections.
async fn select_daemon_bus(link: &LinkState) -> Option<BusKind> {
    let mut step = BusSelectStep::CheckSys;
    loop {
        let system_conn = link.connection_for(BusKind::System);
        let session_conn = link.connection_for(BusKind::Session);
        let found = match step {
            BusSelectStep::CheckSys | BusSelectStep::ReCheckSys => {
                name_has_owner(system_conn.as_ref()).await
            }
            BusSelectStep::CheckSess | BusSelectStep::ReCheckSess => {
                name_has_owner(session_conn.as_ref()).await
            }
            BusSelectStep::ActivateSys => start_service_by_name(system_conn.as_ref()).await,
            BusSelectStep::ActivateSess => start_service_by_name(session_conn.as_ref()).await,
            BusSelectStep::Finished => return None,
        };
        let (action, next_step) = transition(step, found);
        match action {
            NextAction::SelectSystem => return Some(BusKind::System),
            NextAction::SelectSession => return Some(BusKind::Session),
            NextAction::Degraded | NextAction::Idle => return None,
            _ => step = next_step,
        }
    }
}

/// Total `RegisterBridge` attempts per registration pass.
const REGISTER_MAX_ATTEMPTS: u32 = 5;
/// First retry delay; doubles per failed attempt, capped.
const REGISTER_BACKOFF_BASE: Duration = Duration::from_millis(100);
const REGISTER_BACKOFF_CAP: Duration = Duration::from_secs(1);

/// Delay before retrying after failed attempt `attempt` (0-based),
/// or `None` when the attempt budget is spent. Bounded total
/// (≤1.5s) so the watcher pump is never stalled unboundedly; the
/// retry exists because a failed register with an unchanged owner
/// produces no further `NameOwnerChanged` to retry on.
fn register_retry_delay(attempt: u32) -> Option<Duration> {
    if attempt + 1 >= REGISTER_MAX_ATTEMPTS {
        return None;
    }
    let factor = 1u32.checked_shl(attempt).unwrap_or(u32::MAX);
    Some(
        REGISTER_BACKOFF_BASE
            .checked_mul(factor)
            .unwrap_or(REGISTER_BACKOFF_CAP)
            .min(REGISTER_BACKOFF_CAP),
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "registration context is threaded explicitly; a config struct would hide the wiring"
)]
async fn register_on(
    link: &LinkState,
    focused: &SharedFocusedState,
    kind: BusKind,
    outbound: &mpsc::Sender<String>,
    token: &CancellationToken,
) -> bool {
    let Some(conn) = link.connection_for(kind) else {
        return false;
    };
    let mut attempt = 0u32;
    loop {
        match daemon_client::register_with_daemon(&conn).await {
            Ok(()) => {
                link.set_registered(true);
                link.notify_daemon_status(outbound);
                info!(?kind, "registered with daemon");
                link.resync_emit(focused).await;
                // Handshake snapshot: the forwarder (subscribed before
                // register on every path that reaches here) owns the
                // fetch+send on this same connection.
                link.request_snapshot();
                return true;
            }
            Err(e) => {
                let Some(delay) = register_retry_delay(attempt) else {
                    link.set_registered(false);
                    link.notify_daemon_status(outbound);
                    warn!(?kind, error = %e, attempt, "RegisterBridge failed after retries; NameOwnerChanged will retry");
                    return false;
                };
                warn!(?kind, error = %e, attempt, ?delay, "RegisterBridge failed; retrying");
                sleep_or_cancel(token, delay).await;
                if token.is_cancelled() {
                    return false;
                }
                attempt += 1;
            }
        }
    }
}

/// Holds the one live `DomainBlocked` forwarder, if any. The tokio
/// mutex (not std) because the guard is held across the spawn await:
/// serializing replaces is the whole point (see `replace_locked`).
type SubscriptionSlot = Arc<tokio::sync::Mutex<Option<JoinHandle<()>>>>;

async fn spawn_subscription(
    link: &LinkState,
    kind: BusKind,
    outbound: &mpsc::Sender<String>,
    token: &CancellationToken,
) -> Option<JoinHandle<()>> {
    let conn = link.connection_for(kind)?;
    // Capacity 1: a second request while one is queued coalesces in
    // `request_snapshot` instead of piling up fetches. Installing the
    // sender here (under the subscription slot lock) is what gives a
    // bus-switched forwarder fresh receiver wiring; the aborted
    // predecessor's receiver is dropped with its task.
    let (sync_tx, sync_rx) = mpsc::channel(1);
    link.set_snapshot_sender(Some(sync_tx));
    match daemon_client::subscribe_domain_blocked(conn, outbound.clone(), sync_rx, token.clone())
        .await
    {
        Ok(handle) => {
            info!(?kind, "subscribed to DomainBlocked");
            Some(handle)
        }
        Err(e) => {
            link.set_snapshot_sender(None);
            warn!(?kind, error = %e, "DomainBlocked subscription failed");
            None
        }
    }
}

/// Take→abort→spawn→store under the caller's slot guard. Holding
/// the guard across the spawn await is what makes the sequence
/// atomic w.r.t. concurrent replaces (initial selection vs. either
/// watcher): a second replace queues on the lock instead of
/// interleaving, so a just-spawned forwarder can never be
/// overwritten in the slot and leaked as a live duplicate.
async fn replace_locked<F>(guard: &mut Option<JoinHandle<()>>, spawn: F)
where
    F: std::future::Future<Output = Option<JoinHandle<()>>>,
{
    if let Some(old) = guard.take() {
        old.abort();
    }
    *guard = spawn.await;
}

async fn replace_subscription(
    slot: &SubscriptionSlot,
    link: &LinkState,
    kind: BusKind,
    outbound: &mpsc::Sender<String>,
    token: &CancellationToken,
) {
    let mut guard = slot.lock().await;
    replace_locked(&mut guard, spawn_subscription(link, kind, outbound, token)).await;
}

async fn ensure_subscription(
    slot: &SubscriptionSlot,
    link: &LinkState,
    kind: BusKind,
    outbound: &mpsc::Sender<String>,
    token: &CancellationToken,
) {
    let mut guard = slot.lock().await;
    let occupied = matches!(guard.as_ref(), Some(h) if !h.is_finished());
    if !occupied {
        replace_locked(&mut guard, spawn_subscription(link, kind, outbound, token)).await;
    }
}

/// Enqueue the empty snapshot that clears every extension block.
async fn send_empty_snapshot(outbound: &mpsc::Sender<String>, token: &CancellationToken) {
    let frame = match BlockedDomainsSyncMessage::empty().to_json() {
        Ok(frame) => frame,
        Err(e) => {
            warn!(error = %e, "empty blocked_domains_sync serialization failed; not sent");
            return;
        }
    };
    tokio::select! {
        _ = token.cancelled() => {}
        sent = outbound.send(frame) => {
            if sent.is_err() {
                warn!("outbound frame queue closed; empty snapshot not sent");
            }
        }
    }
}

async fn execute_watcher_action(
    action: WatcherAction,
    kind: BusKind,
    link: &Arc<LinkState>,
    focused: &SharedFocusedState,
    outbound: &mpsc::Sender<String>,
    token: &CancellationToken,
    slot: &SubscriptionSlot,
) {
    match action {
        WatcherAction::Ignore => {}
        WatcherAction::MarkUnregistered => {
            link.set_registered(false);
            // Confirmed daemon loss: clear every block in the
            // extension. Sent directly from the watcher because the
            // forwarder's stream dies with the daemon. Race: a signal
            // the forwarder buffered just before the loss could still
            // be enqueued after this clear; the reconnect handshake
            // snapshot is authoritative and repairs any residue.
            send_empty_snapshot(outbound, token).await;
            link.notify_daemon_status(outbound);
            info!(?kind, "daemon disappeared; emission gated, bus retained");
        }
        WatcherAction::Register { subscribe: true } => {
            link.set_selected(Some(kind));
            replace_subscription(slot, link, kind, outbound, token).await;
            register_on(link, focused, kind, outbound, token).await;
        }
        WatcherAction::Register { subscribe: false } => {
            ensure_subscription(slot, link, kind, outbound, token).await;
            register_on(link, focused, kind, outbound, token).await;
        }
        WatcherAction::ReRegister => {
            link.set_registered(false);
            info!(
                ?kind,
                "daemon restarted; re-registering without resubscribing"
            );
            register_on(link, focused, kind, outbound, token).await;
        }
    }
}

#[zbus::proxy(
    default_service = "org.freedesktop.DBus",
    default_path = "/org/freedesktop/DBus",
    interface = "org.freedesktop.DBus"
)]
trait DBusFdo {
    #[zbus(signal)]
    fn name_owner_changed(
        &self,
        name: String,
        old_owner: String,
        new_owner: String,
    ) -> zbus::Result<()>;
}

async fn sleep_or_cancel(token: &CancellationToken, delay: Duration) {
    tokio::select! {
        _ = token.cancelled() => {}
        _ = tokio::time::sleep(delay) => {}
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "watcher context is threaded explicitly; a config struct would hide the wiring"
)]
async fn handle_owner_change(
    name: &str,
    old_owner: &str,
    new_owner: &str,
    kind: BusKind,
    link: &Arc<LinkState>,
    focused: &SharedFocusedState,
    outbound: &mpsc::Sender<String>,
    token: &CancellationToken,
    slot: &SubscriptionSlot,
) {
    if name != DAEMON_BUS_NAME {
        return;
    }
    let Some(change) = classify_owner_change(old_owner, new_owner) else {
        return;
    };
    let action = watcher_action(change, link.is_registered(), link.selected() == Some(kind));
    execute_watcher_action(action, kind, link, focused, outbound, token, slot).await;
}

#[allow(
    clippy::too_many_arguments,
    reason = "watcher context is threaded explicitly; a config struct would hide the wiring"
)]
async fn pump_name_owner_stream(
    mut stream: NameOwnerChangedStream,
    kind: BusKind,
    link: &Arc<LinkState>,
    focused: &SharedFocusedState,
    outbound: &mpsc::Sender<String>,
    token: &CancellationToken,
    slot: &SubscriptionSlot,
) {
    while !token.is_cancelled() {
        tokio::select! {
            _ = token.cancelled() => return,
            next = stream.next() => {
                let Some(message) = next else { break };
                match message.args() {
                    Ok(args) => {
                        handle_owner_change(&args.name, &args.old_owner, &args.new_owner, kind, link, focused, outbound, token, slot).await;
                    }
                    Err(e) => warn!(error = %e, "NameOwnerChanged args failed to deserialize"),
                }
            }
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "watcher context is threaded explicitly; a config struct would hide the wiring"
)]
async fn watch_connection(
    conn: Connection,
    kind: BusKind,
    link: Arc<LinkState>,
    focused: SharedFocusedState,
    outbound: mpsc::Sender<String>,
    token: CancellationToken,
    slot: SubscriptionSlot,
) {
    while !token.is_cancelled() {
        let proxy = match DBusFdoProxy::new(&conn).await {
            Ok(p) => p,
            Err(e) => {
                warn!(?kind, error = %e, "name watch: failed to create DBus proxy, retrying in 1s");
                sleep_or_cancel(&token, Duration::from_secs(1)).await;
                continue;
            }
        };
        let stream = match proxy.receive_name_owner_changed().await {
            Ok(s) => s,
            Err(e) => {
                warn!(?kind, error = %e, "name watch: failed to subscribe, retrying in 1s");
                sleep_or_cancel(&token, Duration::from_secs(1)).await;
                continue;
            }
        };
        pump_name_owner_stream(stream, kind, &link, &focused, &outbound, &token, &slot).await;
        if token.is_cancelled() {
            return;
        }
        warn!(
            ?kind,
            "name watch: NameOwnerChanged stream ended, restarting in 1s"
        );
        sleep_or_cancel(&token, Duration::from_secs(1)).await;
    }
}

async fn open_connections(link: &LinkState) {
    match Connection::system().await {
        Ok(conn) => link.set_system_connection(Some(conn)),
        Err(e) => warn!(error = %e, "system bus unavailable; continuing without it"),
    }
    match Connection::session().await {
        Ok(conn) => link.set_session_connection(Some(conn)),
        Err(e) => warn!(error = %e, "session bus unavailable; continuing without it"),
    }
}

async fn export_on_both(link: &Arc<LinkState>, focused: &SharedFocusedState) {
    for kind in [BusKind::System, BusKind::Session] {
        let Some(conn) = link.connection_for(kind) else {
            continue;
        };
        let service = BridgeService::new(focused.clone(), link.clone());
        match conn.object_server().at(BRIDGE_OBJECT_PATH, service).await {
            Ok(_) => info!(?kind, "exported Bridge interface"),
            Err(e) => warn!(?kind, error = %e, "Bridge interface export failed"),
        }
    }
}

/// Own the dual-bus lifecycle until cancellation: open both buses,
/// export the Bridge interface on both first, watch
/// `NameOwnerChanged` on both, run the 4-step selection, subscribe
/// and reverse-register on the selected bus — or run degraded
/// (fail-open) when no daemon answers on either bus.
pub async fn run(
    link: Arc<LinkState>,
    focused: SharedFocusedState,
    outbound: mpsc::Sender<String>,
    token: CancellationToken,
) {
    open_connections(&link).await;
    export_on_both(&link, &focused).await;
    let slot: SubscriptionSlot = Arc::new(tokio::sync::Mutex::new(None));
    spawn_watchers(&link, &focused, &outbound, &token, &slot);
    match select_daemon_bus(&link).await {
        Some(kind) => {
            info!(?kind, "daemon found");
            link.set_selected(Some(kind));
            replace_subscription(&slot, &link, kind, &outbound, &token).await;
            register_on(&link, &focused, kind, &outbound, &token).await;
        }
        None => {
            link.notify_daemon_status(&outbound);
            warn!(
                "daemon unreachable on both buses — degraded mode, native messaging keeps running"
            );
        }
    }
    token.cancelled().await;
    let handle = slot.lock().await.take();
    if let Some(handle) = handle {
        handle.abort();
    }
    info!("bus resolution task finished");
}

fn spawn_watchers(
    link: &Arc<LinkState>,
    focused: &SharedFocusedState,
    outbound: &mpsc::Sender<String>,
    token: &CancellationToken,
    slot: &SubscriptionSlot,
) {
    for kind in [BusKind::System, BusKind::Session] {
        if let Some(conn) = link.connection_for(kind) {
            tokio::spawn(watch_connection(
                conn,
                kind,
                link.clone(),
                focused.clone(),
                outbound.clone(),
                token.clone(),
                slot.clone(),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transition_table_covers_every_step_arm() {
        // Given every (step, found) pair of the plugin's switch,
        // When transitioned, Then the mirror-image action/step results.
        use BusSelectStep::*;
        use NextAction::*;
        let cases: [(BusSelectStep, bool, NextAction, BusSelectStep); 13] = [
            (CheckSys, true, SelectSystem, Finished),
            (CheckSys, false, CheckSession, CheckSess),
            (CheckSess, true, SelectSession, Finished),
            (CheckSess, false, ActivateSystem, ActivateSys),
            (ActivateSys, true, CheckSystem, ReCheckSys),
            (ActivateSys, false, ActivateSession, ActivateSess),
            (ReCheckSys, true, SelectSystem, Finished),
            (ReCheckSys, false, ActivateSession, ActivateSess),
            (ActivateSess, true, CheckSession, ReCheckSess),
            (ActivateSess, false, Degraded, Finished),
            (ReCheckSess, true, SelectSession, Finished),
            (ReCheckSess, false, Degraded, Finished),
            (Finished, true, Idle, Finished),
        ];
        for (step, found, want_action, want_step) in cases {
            assert_eq!(
                transition(step, found),
                (want_action, want_step),
                "step {step:?} found={found}"
            );
        }
    }

    #[test]
    fn classify_owner_change_covers_all_four_shapes() {
        // Given each old/new owner emptiness combination.
        // Then disappeared/appeared/restarted/noise classify distinctly.
        assert_eq!(
            classify_owner_change(":1.42", ""),
            Some(OwnerChange::Disappeared)
        );
        assert_eq!(
            classify_owner_change("", ":1.7"),
            Some(OwnerChange::Appeared)
        );
        assert_eq!(
            classify_owner_change(":1.42", ":1.43"),
            Some(OwnerChange::Restarted)
        );
        assert_eq!(classify_owner_change("", ""), None);
    }

    #[test]
    fn watcher_action_covers_all_arms_and_guards() {
        // Given disappeared (any state): always clear the gate.
        assert_eq!(
            watcher_action(OwnerChange::Disappeared, true, true),
            WatcherAction::MarkUnregistered
        );
        assert_eq!(
            watcher_action(OwnerChange::Disappeared, false, false),
            WatcherAction::MarkUnregistered
        );

        // Given appeared while registered: early-return, no-op.
        assert_eq!(
            watcher_action(OwnerChange::Appeared, true, false),
            WatcherAction::Ignore
        );

        // Given appeared on a new bus: subscribe there, then register.
        assert_eq!(
            watcher_action(OwnerChange::Appeared, false, false),
            WatcherAction::Register { subscribe: true }
        );

        // Given appeared on the selected bus: register, keep subscription.
        assert_eq!(
            watcher_action(OwnerChange::Appeared, false, true),
            WatcherAction::Register { subscribe: false }
        );

        // Given a same-bus restart: re-register, never resubscribe.
        assert_eq!(
            watcher_action(OwnerChange::Restarted, true, true),
            WatcherAction::ReRegister
        );
        assert_eq!(
            watcher_action(OwnerChange::Restarted, false, true),
            WatcherAction::ReRegister
        );
    }

    #[tokio::test]
    async fn mark_unregistered_clears_blocks_then_reports_status() {
        // Given a registered, selected link.
        let link = Arc::new(LinkState::new());
        link.set_registered(true);
        link.set_selected(Some(BusKind::Session));
        let (outbound, mut frames) = mpsc::channel(4);
        let slot: SubscriptionSlot = Arc::new(tokio::sync::Mutex::new(None));

        // When the daemon disappears, Then the empty snapshot precedes
        // the daemon_status false frame.
        execute_watcher_action(
            WatcherAction::MarkUnregistered,
            BusKind::Session,
            &link,
            &SharedFocusedState::new(),
            &outbound,
            &CancellationToken::new(),
            &slot,
        )
        .await;
        assert_eq!(
            frames.try_recv().expect("empty sync frame"),
            r#"{"type":"blocked_domains_sync","domains":[]}"#
        );
        assert_eq!(
            frames.try_recv().expect("daemon_status frame"),
            r#"{"type":"daemon_status","connected":false}"#
        );
        assert!(!link.is_registered());
    }

    #[test]
    fn register_retry_backoff_is_bounded_and_capped() {
        // Given failed attempts 0..4 of a 5-attempt budget.
        // Then delays double from the base and respect the cap, and
        // the budget ends with no further delay.
        assert_eq!(register_retry_delay(0), Some(Duration::from_millis(100)));
        assert_eq!(register_retry_delay(1), Some(Duration::from_millis(200)));
        assert_eq!(register_retry_delay(2), Some(Duration::from_millis(400)));
        assert_eq!(register_retry_delay(3), Some(Duration::from_millis(800)));
        assert_eq!(register_retry_delay(4), None);

        // Total bounded stall across all retries.
        let total: Duration = (0..REGISTER_MAX_ATTEMPTS)
            .filter_map(register_retry_delay)
            .sum();
        assert_eq!(total, Duration::from_millis(1500));
    }

    /// Counts live forwarder tasks; dropping the guard (task end or
    /// abort) decrements, so a leaked duplicate stays counted.
    struct AliveGuard(Arc<std::sync::atomic::AtomicUsize>);

    impl AliveGuard {
        fn new(counter: Arc<std::sync::atomic::AtomicUsize>) -> Self {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Self(counter)
        }
    }

    impl Drop for AliveGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    async fn delayed_forwarder(
        alive: Arc<std::sync::atomic::AtomicUsize>,
        delay: Duration,
    ) -> Option<JoinHandle<()>> {
        tokio::time::sleep(delay).await;
        Some(tokio::spawn(async move {
            let _guard = AliveGuard::new(alive);
            tokio::time::sleep(Duration::from_secs(30)).await;
        }))
    }

    async fn replace_into(
        slot: SubscriptionSlot,
        alive: Arc<std::sync::atomic::AtomicUsize>,
        delay: Duration,
    ) {
        let mut guard = slot.lock().await;
        replace_locked(&mut guard, delayed_forwarder(alive, delay)).await;
    }

    #[tokio::test]
    async fn concurrent_replaces_leave_exactly_one_live_forwarder() {
        use std::sync::atomic::Ordering;
        use std::time::Instant;
        // Given an empty slot and two spawns of very different
        // latency racing to replace into it (fast one finishing its
        // spawn while the slow one is still in flight).
        let slot: SubscriptionSlot = Arc::new(tokio::sync::Mutex::new(None));
        let alive = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let slow = tokio::spawn(replace_into(
            slot.clone(),
            alive.clone(),
            Duration::from_millis(50),
        ));
        let fast = tokio::spawn(replace_into(slot.clone(), alive.clone(), Duration::ZERO));
        let _ = slow.await;
        let _ = fast.await;

        // Then (serialized replaces) exactly one forwarder is live
        // in the slot: the loser was aborted, never leaked.
        let deadline = Instant::now() + Duration::from_secs(2);
        while alive.load(Ordering::SeqCst) != 1 {
            assert!(
                Instant::now() < deadline,
                "live forwarders: {}",
                alive.load(Ordering::SeqCst)
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let guard = slot.lock().await;
        assert!(matches!(guard.as_ref(), Some(h) if !h.is_finished()));
    }
}
