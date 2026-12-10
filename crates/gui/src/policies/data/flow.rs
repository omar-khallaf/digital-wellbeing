//! PoliciesFlow — independent background task that listens for D-Bus signals
//! and presence events, fetches fresh data via the repository, patches the
//! ViewModel in-place, and emits it to the GPUI thread.
//!
//! The `PoliciesViewModel` persists across updates (like a Compose ViewModel)
//! and is patched in-place rather than rebuilt from a builder function.

use std::sync::Arc;
use std::sync::atomic::AtomicU8;

use futures::StreamExt;
use tokio::sync::broadcast;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::app::Tab;
use crate::dbus::DaemonPresenceEvent;
use crate::policies::PoliciesViewModel;

use super::repo::PoliciesRepo;

/// Discriminated flow events forwarded from D-Bus signal subscriptions
/// to the main loop, so each signal triggers the correct action.
enum FlowSignal {
    PolicyChanged,
    /// One of the signal forwarding streams ended (transient D-Bus glitch).
    /// Triggers re-subscription on the next loop iteration.
    SignalStreamEnded,
}

/// Spawn the policies background flow.
///
/// The flow maintains a persistent `PoliciesViewModel` that is refreshed
/// on any trigger (policy_changed signal / daemon reconnect / manual refresh).
pub fn spawn_policies_flow(
    repo: PoliciesRepo,
    uid: u32,
    is_admin: bool,
    active_tab: Arc<AtomicU8>,
    mut presence_rx: broadcast::Receiver<DaemonPresenceEvent>,
    mut refresh_rx: broadcast::Receiver<()>,
    vm_tx: watch::Sender<Option<Arc<PoliciesViewModel>>>,
) {
    // uid-free daemon surface: caller identity comes from SO_PEERCRED.
    let _ = uid;
    tokio::spawn(async move {
        let (signal_tx, mut signal_rx) = tokio::sync::mpsc::unbounded_channel::<FlowSignal>();
        let mut generation: u64 = 0;
        let mut proxy_subscribed = false;
        let mut daemon_available = true;

        let mut current_vm = PoliciesViewModel {
            is_admin,
            ..Default::default()
        };
        // Set when a fetch-triggering event arrives while the Policies
        // screen is hidden; the activation refresh consumes it.
        let mut dirty = false;

        info!("policies flow started");

        loop {
            if !proxy_subscribed && daemon_available {
                match repo.proxy().await {
                    Ok(p) => {
                        if let Ok(mut stream) = p.receive_policy_changed().await {
                            let tx = signal_tx.clone();
                            tokio::spawn(async move {
                                while stream.next().await.is_some() {
                                    let _ = tx.send(FlowSignal::PolicyChanged);
                                }
                                warn!("policies flow: policy_changed signal stream ended");
                                let _ = tx.send(FlowSignal::SignalStreamEnded);
                            });
                        }
                        proxy_subscribed = true;
                    }
                    Err(e) => {
                        warn!("policies flow: cannot create proxy for signals: {e}");
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    }
                }
            }

            tokio::select! {
                biased;
                Ok(event) = presence_rx.recv() => {
                    match event {
                        DaemonPresenceEvent::Appeared(_) => {
                            info!("policies: daemon appeared, reconnecting");
                            let ok = repo.bus.re_resolve().await;
                            daemon_available = ok;
                            proxy_subscribed = false;
                            if ok {
                                fetch_when_active(&active_tab, &repo, &mut current_vm, &vm_tx, &mut generation, &mut dirty).await;
                            }
                        }
                        DaemonPresenceEvent::Disappeared => {
                            warn!("policies: daemon disappeared");
                            daemon_available = false;
                        }
                    }
                }
                signal = signal_rx.recv() => {
                    match signal {
                        Some(FlowSignal::PolicyChanged) => {
                            if daemon_available {
                                fetch_when_active(&active_tab, &repo, &mut current_vm, &vm_tx, &mut generation, &mut dirty).await;
                            }
                        }
                        Some(FlowSignal::SignalStreamEnded) => {
                            warn!("policies flow: signal stream lost — will re-subscribe");
                            proxy_subscribed = false;
                        }
                        None => {}
                    }
                }
                Ok(_) = refresh_rx.recv() => {
                    // Activation catch-up / initial load: fetch only
                    // when stale or never loaded, only while active.
                    if dirty
                        || current_vm.data.is_none()
                        || !Tab::Policies.is_active(&active_tab)
                    {
                        fetch_when_active(&active_tab, &repo, &mut current_vm, &vm_tx, &mut generation, &mut dirty).await;
                    }
                }
            };
        }
    });
}

/// Full-fetch policies when its screen is active (clearing `dirty`
/// on an applied fetch); while hidden, mark `dirty` so the
/// activation refresh performs one catch-up fetch.
async fn fetch_when_active(
    active_tab: &AtomicU8,
    repo: &PoliciesRepo,
    vm: &mut PoliciesViewModel,
    tx: &watch::Sender<Option<Arc<PoliciesViewModel>>>,
    generation: &mut u64,
    dirty: &mut bool,
) {
    if Tab::Policies.is_active(active_tab) {
        *generation += 1;
        let my_gen = *generation;
        if do_full_fetch(repo, vm, tx, my_gen, generation).await {
            *dirty = false;
        }
    } else {
        *dirty = true;
    }
}

/// Fetch ALL policies data and update the ViewModel's raw data + derived state.
///
/// Falls back to the last good state on error — the VM is never cleared.
/// Returns `true` when the fetched data was applied to the VM.
async fn do_full_fetch(
    repo: &PoliciesRepo,
    vm: &mut PoliciesViewModel,
    tx: &watch::Sender<Option<Arc<PoliciesViewModel>>>,
    fetch_gen: u64,
    generation: &mut u64,
) -> bool {
    match repo.fetch_all().await {
        Ok(data) => {
            if fetch_gen != *generation {
                return false;
            }
            vm.data = Some(data);
            vm.recompute_derived();
            let _ = tx.send(Some(Arc::new(vm.clone())));
            true
        }
        Err(e) => {
            warn!("policies: fetch_all failed: {e}");
            false
        }
    }
}
