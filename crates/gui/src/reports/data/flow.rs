//! ReportsFlow — independent background task with signal-triggered refresh,
//! presence-aware reconnection, and timeout-guarded D-Bus fetches.
//!
//! The `ReportsViewModel` persists across updates (like a Compose ViewModel)
//! and is patched in-place rather than rebuilt from a builder function.

use std::sync::Arc;
use std::sync::atomic::AtomicU8;

use futures::StreamExt;
use tokio::sync::RwLock;
use tokio::sync::broadcast;
use tokio::sync::watch;
use tracing::{info, warn};
use wellbeing_core::DateRange;

use crate::app::Tab;
use crate::dbus::DaemonPresenceEvent;
use crate::reports::ReportsViewModel;

use super::repo::ReportsRepo;

/// Discriminated flow events forwarded from D-Bus signal subscriptions
/// to the main loop, so each signal triggers the correct action.
enum FlowSignal {
    AppBlocked,
    PolicyChanged,
    DomainBlocked,
    UsageUpdated,
    /// One of the signal forwarding streams ended (transient D-Bus glitch).
    /// Triggers re-subscription on the next loop iteration.
    SignalStreamEnded,
}

pub struct FlowState {
    pub uid: u32,
    pub selected_range: Arc<RwLock<DateRange>>,
    /// Active screen ([`Tab::code`]); this flow fetches only while it
    /// reads `Tab::Reports` and defers (dirty) while hidden.
    pub active_tab: Arc<AtomicU8>,
}

/// Refreshes on:
/// - `policy_changed` / `usage_updated` D-Bus signals (`app_blocked` /
///   `domain_blocked` are ignored: the reports VM carries no blocked
///   state, so those signals trigger no fetch)
/// - Daemon presence change (reconnect)
/// - Manual refresh trigger (range change / activation catch-up)
pub fn spawn_reports_flow(
    repo: ReportsRepo,
    state: Arc<FlowState>,
    mut presence_rx: broadcast::Receiver<DaemonPresenceEvent>,
    mut refresh_rx: broadcast::Receiver<()>,
    vm_tx: watch::Sender<Option<Arc<ReportsViewModel>>>,
) {
    // uid-free daemon surface: caller identity comes from SO_PEERCRED.
    let _ = state.uid;
    tokio::spawn(async move {
        let (signal_tx, mut signal_rx) = tokio::sync::mpsc::unbounded_channel::<FlowSignal>();
        let mut proxy_subscribed = false;
        let mut daemon_available = true;

        // Persistent ViewModel — like a Compose ViewModel with StateFlow.
        let mut current_vm = ReportsViewModel::default();
        let mut generation: u64 = 0;
        // Set when a fetch-triggering event arrives while the Reports
        // screen is hidden; the activation refresh consumes it.
        let mut dirty = false;
        // Range of the last applied fetch, so an activation refresh
        // with an unchanged range and clean state does not refetch.
        let mut fetched_range: Option<DateRange> = None;

        info!("reports flow started");

        loop {
            if !proxy_subscribed && daemon_available {
                match repo.proxy().await {
                    Ok(p) => {
                        if let Ok(mut stream) = p.receive_app_blocked().await {
                            let tx = signal_tx.clone();
                            tokio::spawn(async move {
                                while stream.next().await.is_some() {
                                    let _ = tx.send(FlowSignal::AppBlocked);
                                }
                                warn!("reports flow: app_blocked signal stream ended");
                                let _ = tx.send(FlowSignal::SignalStreamEnded);
                            });
                        }
                        if let Ok(mut stream) = p.receive_policy_changed().await {
                            let tx = signal_tx.clone();
                            tokio::spawn(async move {
                                while stream.next().await.is_some() {
                                    let _ = tx.send(FlowSignal::PolicyChanged);
                                }
                                warn!("reports flow: policy_changed signal stream ended");
                                let _ = tx.send(FlowSignal::SignalStreamEnded);
                            });
                        }
                        if let Ok(mut stream) = p.receive_domain_blocked().await {
                            let tx = signal_tx.clone();
                            tokio::spawn(async move {
                                while stream.next().await.is_some() {
                                    let _ = tx.send(FlowSignal::DomainBlocked);
                                }
                                warn!("reports flow: domain_blocked signal stream ended");
                                let _ = tx.send(FlowSignal::SignalStreamEnded);
                            });
                        }
                        if let Ok(mut stream) = p.receive_usage_updated().await {
                            let tx = signal_tx.clone();
                            tokio::spawn(async move {
                                while stream.next().await.is_some() {
                                    let _ = tx.send(FlowSignal::UsageUpdated);
                                }
                                warn!("reports flow: usage_updated signal stream ended");
                                let _ = tx.send(FlowSignal::SignalStreamEnded);
                            });
                        }
                        proxy_subscribed = true;
                    }
                    Err(e) => {
                        warn!("reports flow: cannot create proxy for signals: {e}");
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    }
                }
            }

            tokio::select! {
                biased;
                Ok(event) = presence_rx.recv() => {
                    match event {
                        DaemonPresenceEvent::Appeared(_) => {
                            info!("reports: daemon appeared, reconnecting");
                            let ok = repo.bus.re_resolve().await;
                            daemon_available = ok;
                            proxy_subscribed = false;
                            if ok {
                                repo.invalidate_static_cache().await;
                                fetch_when_active(&state, &repo, &mut current_vm, &vm_tx, &mut generation, &mut dirty, &mut fetched_range).await;
                            }
                        }
                        DaemonPresenceEvent::Disappeared => {
                            warn!("reports: daemon disappeared");
                            daemon_available = false;
                        }
                    }
                }
                signal = signal_rx.recv() => {
                    match signal {
                        // Reports data carries no blocked state: these
                        // signals must not trigger (or dirty) a fetch.
                        Some(FlowSignal::AppBlocked) | Some(FlowSignal::DomainBlocked) => {}
                        Some(FlowSignal::PolicyChanged) => {
                            if daemon_available {
                                repo.invalidate_static_cache().await;
                                fetch_when_active(&state, &repo, &mut current_vm, &vm_tx, &mut generation, &mut dirty, &mut fetched_range).await;
                            }
                        }
                        Some(FlowSignal::UsageUpdated) => {
                            if daemon_available {
                                fetch_when_active(&state, &repo, &mut current_vm, &vm_tx, &mut generation, &mut dirty, &mut fetched_range).await;
                            }
                        }
                        Some(FlowSignal::SignalStreamEnded) => {
                            warn!("reports flow: signal stream lost — will re-subscribe");
                            proxy_subscribed = false;
                        }
                        None => {}
                    }
                }
                Ok(_) = refresh_rx.recv() => {
                    // Range change / activation catch-up / initial load.
                    // Fetch only when stale, never loaded, or the
                    // selected range changed since the last fetch.
                    let range = *state.selected_range.read().await;
                    if dirty
                        || current_vm.data.is_none()
                        || fetched_range != Some(range)
                        || !Tab::Reports.is_active(&state.active_tab)
                    {
                        fetch_when_active(&state, &repo, &mut current_vm, &vm_tx, &mut generation, &mut dirty, &mut fetched_range).await;
                    }
                }
            };
        }
    });
}

/// Full-fetch reports when its screen is active (recording the fetched
/// range and clearing `dirty` on an applied fetch); while hidden,
/// mark `dirty` so the activation refresh performs one catch-up fetch.
async fn fetch_when_active(
    state: &FlowState,
    repo: &ReportsRepo,
    vm: &mut ReportsViewModel,
    tx: &watch::Sender<Option<Arc<ReportsViewModel>>>,
    generation: &mut u64,
    dirty: &mut bool,
    fetched_range: &mut Option<DateRange>,
) {
    if Tab::Reports.is_active(&state.active_tab) {
        *generation += 1;
        let my_gen = *generation;
        if let Some(range) = do_full_fetch(repo, state, vm, tx, my_gen, generation).await {
            *fetched_range = Some(range);
            *dirty = false;
        }
    } else {
        *dirty = true;
    }
}

/// Fetch ALL reports data and update the ViewModel's raw data + derived state.
///
/// Falls back to the last good state on error — the VM is never cleared.
/// Returns the fetched range when applied, `None` on error/stale discard.
async fn do_full_fetch(
    repo: &ReportsRepo,
    state: &FlowState,
    vm: &mut ReportsViewModel,
    tx: &watch::Sender<Option<Arc<ReportsViewModel>>>,
    fetch_gen: u64,
    generation: &mut u64,
) -> Option<DateRange> {
    let range = *state.selected_range.read().await;
    match repo.fetch_all(range).await {
        Ok(data) => {
            if fetch_gen != *generation {
                return None;
            }
            vm.data = Some(Arc::new(data));
            vm.recompute_derived(range);
            let _ = tx.send(Some(Arc::new(vm.clone())));
            Some(range)
        }
        Err(e) => {
            warn!("reports: fetch_all failed: {e}");
            None
        }
    }
}
