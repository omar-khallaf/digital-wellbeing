//! DashboardFlow — independent background task that listens for D-Bus signals,
//! presence events, and manual refresh triggers, fetches fresh data via the
//! repository, patches the ViewModel in-place, and emits it to the GPUI thread.
//!
//! Each D-Bus signal triggers a targeted re-fetch:
//! - `PolicyChanged` → full fetch via `fetch_all` (static cache invalidated)
//! - `AppBlocked` → blocked apps only, patches `data.blocked`
//! - `DomainBlocked` → blocked domains only, patches `data.blocked_domains`
//! - `UsageUpdated` → today's summaries/day-events only
//! - `BridgeStatusChanged` → bridge flag only, patched from the payload
//!
//! Fetches run only while the Dashboard screen is active; while hidden
//! the flow marks itself dirty and the activation refresh (sent by
//! `App::switch_tab`) performs one catch-up fetch. The one exception
//! is `BridgeStatusChanged`: its payload is authoritative and the
//! patch is a flag flip, so it applies even while hidden — gating it
//! on the active tab is what left the sidebar showing a stale
//! "Bridge not connected" after a bridge registered on its own.
//!
//! The `DashboardViewModel` persists across updates (like a Compose ViewModel)
//! and is patched in-place rather than rebuilt from a cache — no `cached_data`.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures::StreamExt;
use tokio::sync::broadcast;
use tokio::sync::watch;
use tracing::{info, warn};
use wellbeing_core::{BridgeStatusChangedSignal, DateRange};

use crate::app::Tab;
use crate::dashboard::domain::DashboardViewModel;
use crate::dbus::DaemonPresenceEvent;
use crate::dbus::client::DaemonProxy;

use super::repo::DashboardRepo;

/// Discriminated flow events forwarded from D-Bus signal subscriptions
/// to the main loop, so each signal triggers the correct action.
enum FlowSignal {
    AppBlocked,
    PolicyChanged,
    DomainBlocked,
    UsageUpdated,
    /// Bridge registration truth from the signal payload:
    /// patch-only, no fetch. The uid rides along because a direct
    /// payload patch is not caller-scoped the way refetch triggers
    /// are — on a system-bus daemon another user's bridge flip must
    /// not patch this GUI's flag.
    BridgeStatusChanged {
        uid: u32,
        connected: bool,
    },
    /// One of the signal forwarding streams ended (transient D-Bus glitch).
    /// Triggers re-subscription on the next loop iteration.
    SignalStreamEnded,
}

/// Shared application state that the dashboard flow reads.
pub struct FlowState {
    pub uid: u32,
    /// Active screen ([`Tab::code`]); this flow fetches only while it
    /// reads `Tab::Dashboard` and defers (dirty) while hidden.
    pub active_tab: Arc<std::sync::atomic::AtomicU8>,
}

/// Spawn the dashboard background flow.
///
/// The flow maintains a persistent `DashboardViewModel` that is patched
/// in-place as D-Bus signals arrive:
/// - `PolicyChanged` / daemon reconnect / manual refresh → full fetch
/// - `UsageUpdated` → only today's usage data (`fetch_usage`)
/// - `AppBlocked` → only `get_blocked_apps()`, patches `data.blocked`
/// - `DomainBlocked` → only `get_blocked_domains()`, patches `data.blocked_domains`
/// - `BridgeStatusChanged` → payload flag only, patched even while hidden
pub fn spawn_dashboard_flow(
    repo: DashboardRepo,
    state: std::sync::Arc<FlowState>,
    mut presence_rx: broadcast::Receiver<DaemonPresenceEvent>,
    mut refresh_rx: broadcast::Receiver<()>,
    vm_tx: watch::Sender<Option<Arc<DashboardViewModel>>>,
) {
    // Fetches stay on the uid-free daemon surface (caller identity
    // comes from SO_PEERCRED); `state.uid` filters
    // `BridgeStatusChanged` payloads (see the variant doc) and is
    // passed as both uids for the caller-scoped heal re-read.
    tokio::spawn(async move {
        let (signal_tx, mut signal_rx) = tokio::sync::mpsc::unbounded_channel::<FlowSignal>();
        let mut proxy_subscribed = false;
        let mut daemon_available = true;

        // Persistent ViewModel — like a Compose ViewModel with StateFlow.
        // Accumulates data from signal-driven fetches; never rebuilt from cache.
        let mut current_vm = DashboardViewModel::default();
        let mut gen_cnt: u64 = 0;
        // Set when a fetch-triggering event arrives while the Dashboard
        // screen is hidden; the activation refresh consumes it.
        let mut dirty = false;

        info!("dashboard flow started");

        loop {
            if !proxy_subscribed
                && daemon_available
                && let Some(conn) = repo.bus.try_proxy_conn()
            {
                let mut subscribed = false;
                match tokio::time::timeout(Duration::from_secs(5), DaemonProxy::new(&conn)).await {
                    Ok(Ok(p)) => {
                        if let Ok(mut stream) = p.receive_app_blocked().await {
                            let tx = signal_tx.clone();
                            tokio::spawn(async move {
                                while stream.next().await.is_some() {
                                    let _ = tx.send(FlowSignal::AppBlocked);
                                }
                                warn!("dashboard flow: app_blocked signal stream ended");
                                let _ = tx.send(FlowSignal::SignalStreamEnded);
                            });
                            subscribed = true;
                        }
                        if let Ok(mut stream) = p.receive_policy_changed().await {
                            let tx = signal_tx.clone();
                            tokio::spawn(async move {
                                while stream.next().await.is_some() {
                                    let _ = tx.send(FlowSignal::PolicyChanged);
                                }
                                warn!("dashboard flow: policy_changed signal stream ended");
                                let _ = tx.send(FlowSignal::SignalStreamEnded);
                            });
                            subscribed = true;
                        }
                        if let Ok(mut stream) = p.receive_domain_blocked().await {
                            let tx = signal_tx.clone();
                            tokio::spawn(async move {
                                while stream.next().await.is_some() {
                                    let _ = tx.send(FlowSignal::DomainBlocked);
                                }
                                warn!("dashboard flow: domain_blocked signal stream ended");
                                let _ = tx.send(FlowSignal::SignalStreamEnded);
                            });
                            subscribed = true;
                        }
                        if let Ok(mut stream) = p.receive_usage_updated().await {
                            let tx = signal_tx.clone();
                            tokio::spawn(async move {
                                while stream.next().await.is_some() {
                                    let _ = tx.send(FlowSignal::UsageUpdated);
                                }
                                warn!("dashboard flow: usage_updated signal stream ended");
                                let _ = tx.send(FlowSignal::SignalStreamEnded);
                            });
                            subscribed = true;
                        }
                        if let Ok(mut stream) = p.receive_bridge_status_changed().await {
                            let tx = signal_tx.clone();
                            tokio::spawn(async move {
                                while let Some(message) = stream.next().await {
                                    // The generated args struct drops its
                                    // unnamed payload parameter, so decode
                                    // the struct body directly (the daemon
                                    // emits one `(ub)` struct).
                                    match message
                                        .message()
                                        .body()
                                        .deserialize_unchecked::<BridgeStatusChangedSignal>()
                                    {
                                        Ok(signal) => {
                                            let _ = tx.send(FlowSignal::BridgeStatusChanged {
                                                uid: signal.uid.0,
                                                connected: signal.connected,
                                            });
                                        }
                                        Err(e) => warn!(
                                            "dashboard flow: BridgeStatusChanged body failed to deserialize: {e}"
                                        ),
                                    }
                                }
                                warn!("dashboard flow: bridge_status_changed signal stream ended");
                                let _ = tx.send(FlowSignal::SignalStreamEnded);
                            });
                            subscribed = true;
                        }
                        proxy_subscribed = subscribed;
                    }
                    Ok(Err(e)) => {
                        warn!("dashboard flow: proxy for signals failed: {e}");
                    }
                    Err(_) => {
                        warn!("dashboard flow: proxy for signals timed out");
                    }
                }
                // Subscription heal: a bridge transition missed while
                // the signal streams were down (death/resubscribe
                // window) is closed by one caller-scoped re-read.
                // The fetch is for this GUI's own uid, so no
                // payload-uid filtering applies; on error the flag
                // keeps its last-known value.
                if proxy_subscribed && current_vm.data.is_some() {
                    match repo.get_bridge_status().await {
                        Ok(connected) => {
                            if patch_bridge_connected(
                                &mut current_vm,
                                state.uid,
                                state.uid,
                                connected,
                            ) == BridgePatch::Applied
                            {
                                let _ = vm_tx.send(Some(Arc::new(current_vm.clone())));
                            }
                        }
                        Err(e) => {
                            warn!("dashboard flow: bridge-status heal fetch failed: {e}")
                        }
                    }
                }
            }

            tokio::select! {
                biased;
                Ok(event) = presence_rx.recv() => {
                    match event {
                        DaemonPresenceEvent::Appeared(_) => {
                            info!("dashboard: daemon appeared, reconnecting");
                            let ok = repo.bus.re_resolve().await;
                            daemon_available = ok;
                            proxy_subscribed = false;
                            if ok {
                                repo.invalidate_static_cache().await;
                                fetch_full_when_active(&state, &repo, &mut current_vm, &vm_tx, &mut gen_cnt, &mut dirty).await;
                            }
                        }
                        DaemonPresenceEvent::Disappeared => {
                            warn!("dashboard: daemon disappeared");
                            daemon_available = false;
                        }
                    }
                }
                signal = signal_rx.recv() => {
                    match signal {
                        Some(FlowSignal::PolicyChanged) => {
                            if daemon_available {
                                repo.invalidate_static_cache().await;
                                fetch_full_when_active(&state, &repo, &mut current_vm, &vm_tx, &mut gen_cnt, &mut dirty).await;
                            }
                        }
                        Some(FlowSignal::UsageUpdated) => {
                            if daemon_available {
                                if Tab::Dashboard.is_active(&state.active_tab) {
                                    gen_cnt += 1;
                                    let my_gen = gen_cnt;
                                    if do_usage_fetch(&repo, &mut current_vm, &vm_tx, my_gen, &mut gen_cnt).await {
                                        dirty = false;
                                    }
                                } else {
                                    dirty = true;
                                }
                            }
                        }
                        Some(FlowSignal::DomainBlocked) => {
                            if daemon_available {
                                if Tab::Dashboard.is_active(&state.active_tab) {
                                    match repo.get_blocked_domains().await {
                                        Ok(blocked_domains) => {
                                            if let Some(data_arc) = current_vm.data.as_mut() {
                                                Arc::make_mut(data_arc).blocked_domains =
                                                    blocked_domains;
                                                current_vm.recompute_blocked();
                                                let _ = vm_tx.send(Some(Arc::new(current_vm.clone())));
                                            }
                                        }
                                        Err(e) => warn!("dashboard: blocked domains fetch failed: {e}"),
                                    }
                                } else {
                                    dirty = true;
                                }
                            }
                        }
                        Some(FlowSignal::AppBlocked) => {
                            if daemon_available {
                                if Tab::Dashboard.is_active(&state.active_tab) {
                                    match repo.get_blocked_apps().await {
                                        Ok(blocked) => {
                                            if let Some(data_arc) = current_vm.data.as_mut() {
                                                Arc::make_mut(data_arc).blocked = blocked;
                                                current_vm.recompute_blocked();
                                                let _ = vm_tx.send(Some(Arc::new(current_vm.clone())));
                                            }
                                        }
                                        Err(e) => warn!("dashboard: blocked fetch failed: {e}"),
                                    }
                                } else {
                                    dirty = true;
                                }
                            }
                        }
                        Some(FlowSignal::BridgeStatusChanged { uid, connected }) => {
                            // Deliberately NOT gated on the active tab
                            // (unlike every fetch above): the payload is
                            // authoritative and the patch costs no fetch,
                            // so the sidebar flag stays current while
                            // the Dashboard is hidden. Gated on the
                            // payload uid matching this GUI's effective
                            // uid instead (fetches are caller-scoped by
                            // SO_PEERCRED; a direct patch is not). With
                            // no data yet, mark dirty — the initial
                            // fetch reads truth.
                            if daemon_available {
                                match patch_bridge_connected(
                                    &mut current_vm,
                                    uid,
                                    state.uid,
                                    connected,
                                ) {
                                    BridgePatch::Applied => {
                                        let _ = vm_tx.send(Some(Arc::new(current_vm.clone())));
                                    }
                                    BridgePatch::NoData => dirty = true,
                                    BridgePatch::ForeignUid => {}
                                }
                            }
                        }
                        Some(FlowSignal::SignalStreamEnded) => {
                            warn!("dashboard flow: signal stream lost — will re-subscribe");
                            proxy_subscribed = false;
                        }
                        None => {}
                    }
                }
                Ok(_) = refresh_rx.recv() => {
                    // Activation catch-up (switch_tab) / initial load:
                    // fetch only when stale or never loaded, and only
                    // while this screen is the active one.
                    if dirty
                        || current_vm.data.is_none()
                        || !Tab::Dashboard.is_active(&state.active_tab)
                    {
                        fetch_full_when_active(&state, &repo, &mut current_vm, &vm_tx, &mut gen_cnt, &mut dirty).await;
                    }
                }
            };
        }
    });
}

/// Full-fetch the dashboard when its screen is active (clearing
/// `dirty` on an applied fetch); while hidden, mark `dirty` so the
/// activation refresh performs one catch-up fetch.
async fn fetch_full_when_active(
    state: &FlowState,
    repo: &DashboardRepo,
    vm: &mut DashboardViewModel,
    tx: &watch::Sender<Option<Arc<DashboardViewModel>>>,
    gen_cnt: &mut u64,
    dirty: &mut bool,
) {
    if Tab::Dashboard.is_active(&state.active_tab) {
        *gen_cnt += 1;
        let my_gen = *gen_cnt;
        if do_full_fetch(repo, vm, tx, my_gen, gen_cnt).await {
            *dirty = false;
        }
    } else {
        *dirty = true;
    }
}

/// Fetch ALL dashboard data and update the ViewModel's raw data + derived state.
///
/// Falls back to the last good state on error — the VM is never cleared.
/// Returns `true` when the fetched data was applied to the VM.
async fn do_full_fetch(
    repo: &DashboardRepo,
    vm: &mut DashboardViewModel,
    tx: &watch::Sender<Option<Arc<DashboardViewModel>>>,
    fetch_gen: u64,
    gen_cnt: &mut u64,
) -> bool {
    let today = Utc::now().date_naive();
    // No last-known value before the first full fetch lands.
    let previous_bridge_connected = vm.data.as_ref().is_some_and(|data| data.bridge_connected);
    match repo
        .fetch_all(
            DateRange {
                start: today,
                end: today,
            },
            previous_bridge_connected,
        )
        .await
    {
        Ok(data) => {
            // STALENESS CHECK: if a newer signal arrived, discard this result
            if fetch_gen != *gen_cnt {
                return false;
            }
            vm.data = Some(Arc::new(data));
            vm.recompute_derived();
            let _ = tx.send(Some(Arc::new(vm.clone())));
            true
        }
        Err(e) => {
            warn!("dashboard: fetch_all failed: {e}");
            false
        }
    }
}

/// Targeted `UsageUpdated` patch: refresh only the usage-derived fields
/// in the existing raw data, then recompute derived state. Blocked
/// lists/static metadata keep their values from the last full fetch
/// (their own signals refresh them). Returns `true` when applied;
/// `false` when discarded as stale or no full fetch has landed yet.
async fn do_usage_fetch(
    repo: &DashboardRepo,
    vm: &mut DashboardViewModel,
    tx: &watch::Sender<Option<Arc<DashboardViewModel>>>,
    fetch_gen: u64,
    gen_cnt: &mut u64,
) -> bool {
    let today = Utc::now().date_naive();
    let usage = repo
        .fetch_usage(DateRange {
            start: today,
            end: today,
        })
        .await;
    if fetch_gen != *gen_cnt {
        return false;
    }
    let Some(data_arc) = vm.data.as_mut() else {
        return false;
    };
    let data = Arc::make_mut(data_arc);
    data.day_events = usage.day_events;
    data.day_seed = usage.day_seed;
    data.category_summary = usage.category_summary;
    data.app_summary = usage.app_summary;
    data.title_summary = usage.title_summary;
    data.domain_summary = usage.domain_summary;
    vm.recompute_derived();
    let _ = tx.send(Some(Arc::new(vm.clone())));
    true
}

/// Outcome of a `BridgeStatusChanged` payload patch.
#[derive(Debug, PartialEq)]
enum BridgePatch {
    /// Both flag mirrors flipped; emit the VM.
    Applied,
    /// No full fetch has landed yet; caller marks dirty and the
    /// initial fetch reads the truth.
    NoData,
    /// Payload belongs to another uid (system-bus daemon); ignore.
    ForeignUid,
}

/// Bridge-only patch from a `BridgeStatusChanged` payload: flip the
/// raw flag and its derived mirror on the ViewModel — the only
/// derived field that reads `bridge_connected` (see
/// `DashboardViewModel::recompute_derived`). No full recompute: the
/// pies, top lists, block cards and day timeline are untouched, so
/// the day timeline's `now` no longer refreshes on a bridge patch
/// (it refreshes on the next usage fetch). The payload is
/// authoritative for `own_uid`, so no `get_bridge_status` refetch:
/// cheaper, and it cannot resurrect a superseded flag.
fn patch_bridge_connected(
    vm: &mut DashboardViewModel,
    signal_uid: u32,
    own_uid: u32,
    connected: bool,
) -> BridgePatch {
    if signal_uid != own_uid {
        return BridgePatch::ForeignUid;
    }
    {
        let Some(data_arc) = vm.data.as_mut() else {
            return BridgePatch::NoData;
        };
        Arc::make_mut(data_arc).bridge_connected = connected;
    }
    vm.bridge_connected = connected;
    BridgePatch::Applied
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{BridgePatch, patch_bridge_connected};
    use crate::dashboard::data::repo::DashboardData;
    use crate::dashboard::domain::DashboardViewModel;

    const OWN_UID: u32 = 1000;

    fn vm_with_data(bridge_connected: bool) -> DashboardViewModel {
        DashboardViewModel {
            data: Some(Arc::new(DashboardData {
                blocked: Vec::new(),
                blocked_domains: Vec::new(),
                bridge_connected,
                day_events: Vec::new(),
                day_seed: None,
                category_summary: Vec::new(),
                categories: Vec::new(),
                app_categories: Vec::new(),
                app_summary: Vec::new(),
                title_summary: Vec::new(),
                domain_summary: Vec::new(),
            })),
            ..Default::default()
        }
    }

    // Given loaded data with bridge_connected=false (the stale-flag
    // state after a GUI start that predates bridge registration)
    // When a BridgeStatusChanged{connected:true} patch applies —
    // the handler applies it regardless of the active tab
    // Then the raw flag and the derived ViewModel flag both flip.
    #[test]
    fn bridge_patch_flips_flag_on_loaded_data() {
        let mut vm = vm_with_data(false);
        assert_eq!(
            patch_bridge_connected(&mut vm, OWN_UID, OWN_UID, true),
            BridgePatch::Applied
        );
        assert!(vm.data.expect("data present").bridge_connected);
        assert!(vm.bridge_connected, "derived flag mirrors raw flag");
    }

    // Given loaded data with bridge_connected=true
    // When a BridgeStatusChanged{connected:false} patch applies
    // Then both flags clear.
    #[test]
    fn bridge_patch_clears_flag_on_loaded_data() {
        let mut vm = vm_with_data(true);
        assert_eq!(
            patch_bridge_connected(&mut vm, OWN_UID, OWN_UID, false),
            BridgePatch::Applied
        );
        assert!(!vm.data.expect("data present").bridge_connected);
        assert!(!vm.bridge_connected);
    }

    // Given no data loaded yet
    // When a BridgeStatusChanged patch arrives
    // Then nothing is applied (caller marks dirty; the initial
    // fetch reads the truth) and the ViewModel stays untouched.
    #[test]
    fn bridge_patch_without_data_applies_nothing() {
        let mut vm = DashboardViewModel::default();
        assert_eq!(
            patch_bridge_connected(&mut vm, OWN_UID, OWN_UID, true),
            BridgePatch::NoData
        );
        assert!(vm.data.is_none());
        assert!(!vm.bridge_connected);
    }

    // Given loaded data with bridge_connected=true
    // When a BridgeStatusChanged payload for a DIFFERENT uid arrives
    // (system-bus daemon, another user's bridge disconnect)
    // Then the patch is foreign: flags untouched, no emit/dirty.
    #[test]
    fn bridge_patch_ignores_foreign_uid() {
        let mut vm = vm_with_data(true);
        vm.bridge_connected = true;
        assert_eq!(
            patch_bridge_connected(&mut vm, OWN_UID + 1, OWN_UID, false),
            BridgePatch::ForeignUid
        );
        assert!(vm.data.expect("data present").bridge_connected);
        assert!(vm.bridge_connected);
    }
}
