//! Blocking enforcement engine — orchestration layer.
//!
//! [`EnforcerActor`] receives [`PlatformEvent`]s from the plugin, buffers
//! them for batch persistence, and evaluates policies from the database.
//!
//! - Focus is **always written first**. The event log is true
//!   append-only: Focus always written, Blocked(event_type=8) terminates.
//! - Plugin decides event tag: Focus(tag=0) if app not in BlockedApps,
//!   Block(tag=2) if it is. Daemon writes whatever the plugin sends.
//! - `evaluate_and_enforce` uses the new `evaluate()` function which is
//!   priority-ordered, first-match-wins.
//! - Per-minute tick re-evaluates the single focused app using same `evaluate()`.

mod buffer;
mod handlers;

pub(crate) use buffer::EventBuffer;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{Datelike, Timelike};
use futures::stream::{FuturesUnordered, StreamExt};
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tracing::{debug, error, info, warn};

use wellbeing_core::*;

use super::data::BlockingRepo;
use crate::dbus::BridgeRegistry;
use crate::platform::linux::{BridgeManagerClient, BridgeProxy, PluginManagerClient, ProbeOutcome};
use crate::platform::{Platform, PlatformEvent, PowerEventKind};
use crate::policy::Policy;
use crate::policy::data::PolicyRepo;
use crate::policy::evaluate;
use crate::signal::DaemonSignal;
use crate::store::DbPool;
use crate::store::daos::daily_usage::upserts::ClosedDomainItem;

pub enum InternalEvent {
    /// Flush the event buffer. The optional oneshot sender is signaled
    /// after the flush completes.
    Flush(Option<oneshot::Sender<()>>),
    /// Insert a shutdown event for every registered UID, then flush
    /// the event buffer. Used when the daemon receives SIGTERM/SIGINT
    /// so the shutdown is recorded before exit.
    Shutdown(Option<oneshot::Sender<()>>),
    /// A policy was mutated for the given user. Re-evaluate the currently
    /// focused app and update the blocked-apps map accordingly.
    PolicyChanged { owner_id: Uid },
    /// A plugin (re-)registered for the given user. Tracked focus from
    /// any previous plugin instance is stale (focus may have changed
    /// while it was down), so the actor clears it; the next tick then
    /// probes the new instance via `GetFocusState`.
    PluginRegistered { uid: Uid },
    /// A bridge (re-)registered for the given user. Tracked domain
    /// from any previous bridge instance is stale (the focused tab
    /// may have changed while it was down), so the actor flushes and
    /// clears it; the next tick then probes the new instance via
    /// `GetCurrentDomain`. The blocked-domain map is left intact,
    /// mirroring `forget_focus`: a still-blocked domain is not
    /// re-pushed to the new bridge (emission is transition-only)
    /// until the next evaluation transition or navigation.
    BridgeRegistered { uid: Uid },
}

/// In-memory focused-domain tracking for one uid (bridge events only;
/// domain usage is accumulated from elapsed time, not the app event log).
#[derive(Debug, Clone)]
pub(crate) struct CurrentDomain {
    pub(crate) domain: DomainPattern,
    pub(crate) start_millis: i64,
    /// When this domain was last confirmed (focus receipt or a
    /// successful probe), in clock millis. The tick flush restarts
    /// only `start_millis`; this field drives the probe age bound.
    pub(crate) confirmed_millis: i64,
}

/// Probe every snapshotted bridge in parallel (probe futures own
/// their clients, so no actor borrow is held across the round-trips),
/// returning outcomes sorted by uid for sequential application.
async fn probe_domain_ticks(probes: Vec<DomainTickProbe>) -> Vec<(DomainTickProbe, ProbeOutcome)> {
    let mut futures: FuturesUnordered<_> = probes
        .into_iter()
        .map(|probe| async move {
            let client = BridgeManagerClient::new(probe.uid, probe.proxy.clone());
            let outcome = client.current_domain().await;
            (probe, outcome)
        })
        .collect();
    let mut outcomes = Vec::new();
    while let Some(outcome) = futures.next().await {
        outcomes.push(outcome);
    }
    outcomes.sort_by_key(|(probe, _)| probe.uid.0);
    outcomes
}

/// Schedule coordinates for one evaluation instant. Schedule
/// filtering is minute-granular (the DAO pre-filters by
/// day_mask/minute_of_day), so the minute is part of every policy
/// cache key: a cached entry can never serve a schedule transition
/// stale.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ScheduleKey {
    day_mask: i32,
    minute_of_day: i32,
}

/// Cache key for app policy resolution.
#[derive(Clone, PartialEq, Eq, Hash)]
struct PolicyCacheKey {
    uid: Uid,
    app_id: i32,
    schedule: ScheduleKey,
}

/// Cache key for domain policy resolution (schedule-minute-scoped, as
/// [`PolicyCacheKey`]).
#[derive(Clone, PartialEq, Eq, Hash)]
struct DomainPolicyCacheKey {
    uid: Uid,
    domain: DomainPattern,
    schedule: ScheduleKey,
}

/// Subject of a throttled notification (one app or one domain).
#[derive(Clone, PartialEq, Eq, Hash)]
enum NotifySubject {
    App(AppClass),
    Domain(DomainPattern),
}

/// Last-known focused app for a uid plus when it was last confirmed
/// (event receipt or a plugin `GetFocusState` answer), in clock millis.
#[derive(Clone)]
struct TrackedFocus {
    app_class: AppClass,
    confirmed_millis: i64,
}

/// Maximum age of tracked focus the minute tick trusts without a
/// plugin probe. Bounds staleness from a silently dead plugin (no
/// disconnect cleanup exists for plugin instances) to this window,
/// while still skipping the per-minute `GetFocusState` round-trip
/// for the ticks in between.
const TRACKED_FOCUS_MAX_AGE_MS: i64 = 5 * 60_000;

/// Maximum age of a tracked domain the minute tick trusts without a
/// bridge probe. Bounds staleness from a silently dead bridge to
/// this window, mirroring [`TRACKED_FOCUS_MAX_AGE_MS`]. The same
/// bound gates bridge-ping freshness: a ping stamping liveness
/// within this window skips the probe entirely.
const TRACKED_DOMAIN_MAX_AGE_MS: i64 = 5 * 60_000;

/// Action the domain tick applies for one uid after checking tracked
/// age, the probe answer, and the bridge generation. Pure decision;
/// [`EnforcerActor::apply_domain_tick_outcome`] executes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TickAction {
    /// Tracked domain is fresh: flush elapsed, restart at tick time
    /// (confirmation unchanged), evaluate. No probe was needed.
    EvaluateTracked,
    /// Probe confirms the tracked domain: flush elapsed, restart,
    /// refresh confirmation to now, evaluate.
    ConfirmTracked,
    /// Probe reports a different (or first) domain: flush any old
    /// elapsed, seed the new domain at tick time, evaluate it.
    SeedDomain(DomainPattern),
    /// Probe reports no focused tab: flush + forget, clearing any
    /// blocked entry (unfocus semantics).
    ForgetUnfocused,
    /// Probe unreachable for the captured instance: unregister that
    /// instance only, then flush + forget the tracked domain.
    UnregisterAndForget,
    /// The bridge re-registered during the probe: discard the stale
    /// outcome entirely; the next tick probes the live instance.
    DiscardStaleGeneration,
}

/// Decide the tick action for one uid. Fresh tracked entries never
/// consult the probe result or generation; every probed outcome
/// requires the captured generation to still be current.
pub(crate) fn domain_tick_decision(
    age_ms: i64,
    tracked: Option<&DomainPattern>,
    probe: ProbeOutcome,
    generation_ok: bool,
) -> TickAction {
    if tracked.is_some() && age_ms <= TRACKED_DOMAIN_MAX_AGE_MS {
        return TickAction::EvaluateTracked;
    }
    if !generation_ok {
        return TickAction::DiscardStaleGeneration;
    }
    match (tracked, probe) {
        (Some(tracked_domain), ProbeOutcome::Domain(probed)) if probed == *tracked_domain => {
            TickAction::ConfirmTracked
        }
        (_, ProbeOutcome::Domain(probed)) => TickAction::SeedDomain(probed),
        (_, ProbeOutcome::Unfocused) => TickAction::ForgetUnfocused,
        (_, ProbeOutcome::Unreachable) => TickAction::UnregisterAndForget,
    }
}

/// Per-uid tick snapshot captured before probing: the tracked entry
/// (if any) and the bridge generation the probe was sent to.
pub(crate) struct DomainTickSnapshot {
    pub(crate) tracked: Option<CurrentDomain>,
    pub(crate) instance_id: Option<PluginInstanceId>,
}

/// A uid awaiting a bridge probe, with everything needed to run it
/// without holding the registry lock across the D-Bus call.
struct DomainTickProbe {
    uid: Uid,
    tracked: Option<CurrentDomain>,
    instance_id: PluginInstanceId,
    proxy: BridgeProxy<'static>,
}

pub struct EnforcerActor<P: Platform, C: Clock> {
    pub(crate) blocking_repo: BlockingRepo,
    pub(crate) policy_repo: PolicyRepo,
    pub(crate) blocked_apps:
        Arc<tokio::sync::RwLock<HashMap<Uid, HashMap<AppClass, BlockedAppEntry>>>>,
    /// Blocked domains shared with the D-Bus handlers; written by domain
    /// evaluation on bridge focus events and the minute tick.
    pub(crate) blocked_domains:
        Arc<tokio::sync::RwLock<HashMap<Uid, HashMap<DomainPattern, BlockedDomainEntry>>>>,
    /// Currently focused domain per uid, with its focus start (clock millis).
    pub(crate) current_domains: HashMap<Uid, CurrentDomain>,
    /// Bridge registry shared with the D-Bus interface, so the minute
    /// tick can probe bridges for `GetCurrentDomain` answers.
    pub(crate) bridge_registry: Arc<tokio::sync::RwLock<BridgeRegistry>>,
    platform: Arc<P>,
    pub(crate) clock: C,
    signal_tx: mpsc::Sender<DaemonSignal>,
    pub(crate) event_buffer: EventBuffer,
    internal_tx: mpsc::Sender<InternalEvent>,
    last_midnight_reset: Option<chrono::NaiveDate>,
    /// Per-tick app-id cache shared across delta processing and policy
    /// evaluation, eliminating redundant `SELECT id FROM apps` round-trips
    /// for `AppClass` values that were already ensured during the flush phase.
    app_cache: tokio::sync::Mutex<HashMap<AppClass, i32>>,
    /// Category discriminants per (uid, app_id); invalidated for the
    /// owner on `InternalEvent::PolicyChanged` (policy CRUD and
    /// `SetAppCategory` both emit it). Fetch errors are never cached.
    category_cache: tokio::sync::Mutex<HashMap<(Uid, i32), Vec<i32>>>,
    /// Schedule-resolved policies per (uid, app, day_mask, minute);
    /// invalidated for the owner on policy mutation. Usage is still
    /// queried fresh per evaluation.
    policy_cache: tokio::sync::Mutex<HashMap<PolicyCacheKey, Arc<Vec<Policy>>>>,
    /// Domain counterpart of `policy_cache`.
    domain_policy_cache: tokio::sync::Mutex<HashMap<DomainPolicyCacheKey, Arc<Vec<Policy>>>>,
    /// Last day each (uid, policy, subject) notification fired; at most
    /// one desktop notification per key per calendar day.
    notify_seen: tokio::sync::Mutex<HashMap<(Uid, PolicyId, NotifySubject), chrono::NaiveDate>>,
    /// Last-known focused app per uid, set from Focus/Block events and
    /// cleared by Unfocus/Idle/LogOut/Locked/Power events and plugin
    /// (re-)registration. The minute tick evaluates this instead of a
    /// `GetFocusState` round-trip while it is younger than
    /// `TRACKED_FOCUS_MAX_AGE_MS`; older or unknown entries fall back
    /// to the plugin query (which also detects a dead plugin).
    current_apps: tokio::sync::Mutex<HashMap<Uid, TrackedFocus>>,
    /// Bounded-signal drops, for throttled overflow logging.
    dropped_signals: AtomicU64,
}

impl<P: Platform, C: Clock> EnforcerActor<P, C> {
    pub fn new(
        pool: DbPool,
        platform: Arc<P>,
        clock: C,
        signal_tx: mpsc::Sender<DaemonSignal>,
        blocked_apps: Arc<tokio::sync::RwLock<HashMap<Uid, HashMap<AppClass, BlockedAppEntry>>>>,
        blocked_domains: Arc<
            tokio::sync::RwLock<HashMap<Uid, HashMap<DomainPattern, BlockedDomainEntry>>>,
        >,
        bridge_registry: Arc<tokio::sync::RwLock<BridgeRegistry>>,
    ) -> (Self, mpsc::Receiver<InternalEvent>) {
        let (internal_tx, internal_rx) = mpsc::channel::<InternalEvent>(32);

        (
            Self {
                policy_repo: PolicyRepo::new(pool.clone()),
                blocking_repo: BlockingRepo::new(pool),
                platform,
                blocked_apps,
                blocked_domains,
                current_domains: HashMap::new(),
                bridge_registry,
                clock,
                signal_tx,
                event_buffer: EventBuffer::default(),
                internal_tx,
                last_midnight_reset: None,
                app_cache: tokio::sync::Mutex::new(HashMap::new()),
                category_cache: tokio::sync::Mutex::new(HashMap::new()),
                policy_cache: tokio::sync::Mutex::new(HashMap::new()),
                domain_policy_cache: tokio::sync::Mutex::new(HashMap::new()),
                notify_seen: tokio::sync::Mutex::new(HashMap::new()),
                current_apps: tokio::sync::Mutex::new(HashMap::new()),
                dropped_signals: AtomicU64::new(0),
            },
            internal_rx,
        )
    }

    pub fn flush_handle(&self) -> mpsc::Sender<InternalEvent> {
        self.internal_tx.clone()
    }

    pub fn policy_mutation_handle(&self) -> mpsc::Sender<InternalEvent> {
        self.internal_tx.clone()
    }

    /// Send a self-healing signal (`UsageUpdated`) on the bounded
    /// channel without blocking. At capacity the signal is dropped
    /// and logged at exponentially thinned rate (1st, 2nd, 4th, ...
    /// drops): the channel only fills when the D-Bus emit task is
    /// wedged behind a full buffer of signals, and the next tick
    /// re-emits the state anyway.
    fn emit_signal(&self, signal: DaemonSignal) {
        match self.signal_tx.try_send(signal) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                let dropped = self.dropped_signals.fetch_add(1, Ordering::Relaxed) + 1;
                if dropped == 1 || dropped.is_power_of_two() {
                    error!(
                        dropped_signals = dropped,
                        "signal channel full — dropping signal"
                    );
                }
            }
        }
    }

    /// Send a state-transition signal (`AppBlocked`/`DomainBlocked`/
    /// `BridgeStatusChanged`) via the shared transition sender.
    /// Callers must not hold a map lock across this await.
    async fn emit_transition(&self, signal: DaemonSignal) {
        crate::signal::send_transition(&self.signal_tx, signal).await;
    }

    pub async fn run(
        &mut self,
        mut enforcer_rx: mpsc::Receiver<PlatformEvent>,
        mut internal_rx: mpsc::Receiver<InternalEvent>,
    ) {
        loop {
            tokio::select! {
                event = enforcer_rx.recv() => {
                    match event {
                        Some(event) => self.handle_event(event).await,
                        None => {
                            self.drain_remaining(&mut internal_rx).await;
                            break;
                        }
                    }
                }
                internal = internal_rx.recv() => {
                    match internal {
                        Some(event) => self.handle_internal_event(event, "Timer-triggered flush failed").await,
                        None => {
                            info!("enforcer actor: internal event channel closed");
                            break;
                        }
                    }
                }
            }
        }
    }

    async fn drain_remaining(&mut self, internal_rx: &mut mpsc::Receiver<InternalEvent>) {
        while let Ok(event) = internal_rx.try_recv() {
            self.handle_internal_event(event, "Final flush failed during shutdown")
                .await;
        }
    }

    async fn handle_internal_event(&mut self, event: InternalEvent, error_msg: &str) {
        match event {
            InternalEvent::Flush(ack) => {
                if let Err(e) = self.flush_buffer().await {
                    error!(error = %e, "{}", error_msg);
                } else if let Err(e) = self.evaluate_and_enforce(self.clock.now()).await {
                    error!(error = %e, "Policy evaluation failed on minute-tick");
                }
                if let Err(e) = self.evaluate_domains_and_enforce(self.clock.now()).await {
                    error!(error = %e, "Domain evaluation failed on minute-tick");
                }
                if let Err(e) = self.maybe_midnight_reset().await {
                    error!(error = %e, "midnight_reset failed");
                }
                if let Some(tx) = ack {
                    let _ = tx.send(());
                }
            }
            InternalEvent::Shutdown(ack) => {
                let mut set: std::collections::HashSet<Uid> = self
                    .platform
                    .registry()
                    .read()
                    .await
                    .registered_uids()
                    .into_iter()
                    .collect();
                set.extend(self.event_buffer.uids());
                match self.blocking_repo.uids_with_open_intervals().await {
                    Ok(db_uids) => {
                        set.extend(db_uids);
                    }
                    Err(e) => {
                        error!(error = %e, "Shutdown: db-open UID lookup failed");
                    }
                }
                for uid in set {
                    self.event_buffer.push(
                        PlatformEvent::PowerEvent {
                            kind: PowerEventKind::Shutdown,
                            uid,
                        },
                        self.clock.now(),
                    );
                }
                // Flush so the shutdown events are persisted immediately.
                if let Err(e) = self.flush_buffer().await {
                    error!(error = %e, "Shutdown flush failed");
                }
                if let Err(e) = self.flush_all_current_domains(self.clock.now()).await {
                    error!(error = %e, "Shutdown domain usage flush failed");
                }
                if let Some(tx) = ack {
                    let _ = tx.send(());
                }
            }
            InternalEvent::PolicyChanged { owner_id } => {
                if let Err(e) = self
                    .handle_policy_mutation(owner_id, self.clock.now())
                    .await
                {
                    error!(error = %e, "Policy mutation handler failed");
                }
            }
            InternalEvent::PluginRegistered { uid } => {
                self.forget_focus(uid).await;
            }
            InternalEvent::BridgeRegistered { uid } => {
                // Flush + forget the stale tracked domain; the
                // blocked map stays intact (see the variant doc).
                self.stop_domain_accrual(uid).await;
            }
        }
    }

    pub async fn flush_buffer(&mut self) -> anyhow::Result<()> {
        let now = self.clock.now();
        let all_uids = {
            let mut set: std::collections::HashSet<Uid> =
                self.event_buffer.uids().into_iter().collect();
            set.extend(self.platform.registry().read().await.registered_uids());
            set.extend(self.blocking_repo.uids_with_open_intervals().await?);
            set.into_iter().collect::<Vec<_>>()
        };

        let events = self.event_buffer.drain();
        // Take the cache out under a short lock so the flush transaction
        // never runs with `app_cache` held (concurrent evaluations would
        // stall behind the whole DB transaction). The guard is dropped
        // before any await; entries learned during the flush are merged
        // back afterwards, preserving concurrent inserts (`or_insert`:
        // an app id is immutable once ensured).
        let mut cache = {
            let mut guard = self.app_cache.lock().await;
            std::mem::take(&mut *guard)
        };
        let result = self
            .blocking_repo
            .flush_with_deltas(&events, &all_uids, now, &mut cache)
            .await;
        {
            let mut guard = self.app_cache.lock().await;
            for (app_class, id) in cache {
                guard.entry(app_class).or_insert(id);
            }
        }
        result?;
        Ok(())
    }

    /// Record `uid`'s focused app, confirmed at `confirmed_millis`
    /// (Focus/Block event receipt or a plugin probe answer).
    async fn remember_focus(&self, uid: Uid, app_class: &AppClass, confirmed_millis: i64) {
        self.current_apps.lock().await.insert(
            uid,
            TrackedFocus {
                app_class: app_class.clone(),
                confirmed_millis,
            },
        );
    }

    /// Forget `uid`'s tracked focus (Unfocus/Idle/LogOut/Locked/Power,
    /// plugin (re-)registration, dead-plugin cleanup).
    async fn forget_focus(&self, uid: Uid) {
        self.current_apps.lock().await.remove(&uid);
    }

    /// Tracked focus for `uid`, if any Focus/Block event was seen and
    /// not since cleared. Freshness is the caller's check.
    async fn tracked_focus(&self, uid: Uid) -> Option<TrackedFocus> {
        self.current_apps.lock().await.get(&uid).cloned()
    }

    async fn evaluate_and_enforce(&self, now: chrono::DateTime<chrono::Utc>) -> anyhow::Result<()> {
        let uids = self.platform.registry().read().await.registered_uids();

        // Parallel per-UID evaluation so plugin RTTs overlap.
        let mut futures: FuturesUnordered<_> = uids
            .into_iter()
            .map(|uid| self.evaluate_single_uid(uid, now))
            .collect();

        while let Some(result) = futures.next().await {
            result?;
        }
        Ok(())
    }

    /// Whether `uid`'s registered plugin pinged within the trust
    /// window. A stamp ahead of the enforcer clock (negative age,
    /// e.g. a wall-clock step) is not trusted as fresh.
    async fn plugin_ping_fresh(&self, uid: Uid, now_millis: i64) -> bool {
        let Some(last_ping) = self
            .platform
            .registry()
            .read()
            .await
            .last_ping_millis_for_uid(uid)
        else {
            return false;
        };
        (0..=TRACKED_DOMAIN_MAX_AGE_MS).contains(&(now_millis - last_ping))
    }

    /// Query one UID's current focus and enforce policies. Used by
    /// [`evaluate_and_enforce`] to parallelise per-UID plugin RTTs.
    async fn evaluate_single_uid(
        &self,
        uid: Uid,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        // Fresh tracked focus (set from Focus/Block events): the tick
        // needs no plugin round-trip. Unknown uids (actor start) and
        // entries older than TRACKED_FOCUS_MAX_AGE_MS fall through to
        // the `GetFocusState` query below, which re-seeds the entry
        // and detects a silently dead plugin (unregister cleanup).
        let tracked = self.tracked_focus(uid).await;
        if let Some(tracked) = &tracked
            && now.timestamp_millis() - tracked.confirmed_millis <= TRACKED_FOCUS_MAX_AGE_MS
        {
            let app_class = &tracked.app_class;
            debug!(?uid, %app_class, "evaluate_and_enforce: evaluating tracked focused app");
            self.evaluate_and_apply(uid, app_class, now).await?;
            self.emit_signal(DaemonSignal::UsageUpdated { uid });
            return Ok(());
        }
        // A fresh plugin ping proves the plugin is alive without a
        // probe round-trip (which the system-bus policy may deny):
        // a stale tracked entry still evaluates and emits,
        // while an untracked uid is alive-but-unfocused, so the tick
        // skips silently — no probe, no unregister, no emit.
        if self.plugin_ping_fresh(uid, now.timestamp_millis()).await {
            if let Some(tracked) = &tracked {
                debug!(?uid, %tracked.app_class, "evaluate_and_enforce: evaluating stale tracked focused app (plugin ping fresh)");
                self.evaluate_and_apply(uid, &tracked.app_class, now)
                    .await?;
                self.emit_signal(DaemonSignal::UsageUpdated { uid });
            }
            return Ok(());
        }
        let reg = self.platform.registry();
        let proxy = {
            let guard = reg.read().await;
            guard.focus_proxy_for_uid(uid)
        };

        let Some((uid, proxy)) = proxy else {
            debug!(
                ?uid,
                "evaluate_and_enforce: no plugin registered — skipping"
            );
            return Ok(());
        };

        let client = PluginManagerClient::new(uid, proxy);
        let focused = client.current_focus().await;

        let Some(event) = focused else {
            debug!(
                ?uid,
                "evaluate_and_enforce: plugin unreachable — cleaning up stale registration"
            );
            reg.write().await.unregister_by_uid(uid);
            self.forget_focus(uid).await;
            return Ok(());
        };
        let Some(app_class) = event.app_class() else {
            debug!(
                ?uid,
                "evaluate_and_enforce: current focus has no app_class — skipping"
            );
            self.forget_focus(uid).await;
            self.emit_signal(DaemonSignal::UsageUpdated { uid });
            return Ok(());
        };

        // Seed tracked focus from the authoritative plugin answer so
        // later ticks skip the round-trip.
        self.remember_focus(uid, app_class, now.timestamp_millis())
            .await;
        debug!(?uid, %app_class, "evaluate_and_enforce: evaluating focused app");

        self.evaluate_and_apply(uid, app_class, now).await?;
        self.emit_signal(DaemonSignal::UsageUpdated { uid });
        Ok(())
    }

    /// Evaluate a specific app for a uid and apply the result to blocked_apps.
    /// Emits AppBlocked signals as needed.
    /// Used by handle_event (with event payload data) and evaluate_and_enforce
    /// (with re-queried GetFocusState data).
    async fn evaluate_and_apply(
        &self,
        uid: Uid,
        app_class: &AppClass,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        match self.evaluate_single_app(uid, app_class, now).await? {
            Some(entry) => {
                let reason = entry.reason;
                let was_new = self
                    .blocked_apps
                    .write()
                    .await
                    .entry(uid)
                    .or_default()
                    .insert(app_class.clone(), entry)
                    .is_none();
                if was_new {
                    info!(
                        ?uid, %app_class, ?reason,
                        "evaluate_and_apply: NEW block — emitting AppBlocked {{blocked: true}}"
                    );
                    self.emit_transition(DaemonSignal::AppBlocked {
                        uid,
                        app_class: app_class.clone(),
                        blocked: true,
                        reason,
                    })
                    .await;
                } else {
                    debug!(
                        ?uid, %app_class,
                        "evaluate_and_apply: app was already blocked — no signal"
                    );
                }
            }
            None => {
                if self
                    .blocked_apps
                    .write()
                    .await
                    .entry(uid)
                    .or_default()
                    .remove(app_class)
                    .is_some()
                {
                    info!(
                        ?uid, %app_class,
                        "evaluate_and_apply: unblocked — emitting AppBlocked {{blocked: false}}"
                    );
                    self.emit_transition(DaemonSignal::AppBlocked {
                        uid,
                        app_class: app_class.clone(),
                        blocked: false,
                        reason: BlockReason::AppBlock,
                    })
                    .await;
                }
            }
        }
        Ok(())
    }

    /// Drop cached categories/policies/notifications for `owner` so the
    /// re-evaluation after a mutation reads fresh rows. Tracked focus
    /// (focus state is unchanged by mutations) and the app-id cache
    /// (ids are immutable once ensured) are unaffected.
    async fn invalidate_caches_for(&self, owner: Uid) {
        self.category_cache
            .lock()
            .await
            .retain(|(uid, _), _| *uid != owner);
        self.policy_cache
            .lock()
            .await
            .retain(|key, _| key.uid != owner);
        self.domain_policy_cache
            .lock()
            .await
            .retain(|key, _| key.uid != owner);
        self.notify_seen
            .lock()
            .await
            .retain(|(uid, _, _), _| *uid != owner);
    }

    /// Whether (uid, policy, subject) has not yet fired today
    /// (injected clock). Read-only: the firing is recorded only after
    /// the notification actually succeeds, so a transient failure
    /// retries at the next evaluation instead of suppressing the
    /// policy for the whole day.
    async fn notify_due(
        &self,
        uid: Uid,
        policy_id: PolicyId,
        subject: &NotifySubject,
        now: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        let today = now.date_naive();
        let seen = self.notify_seen.lock().await;
        match seen.get(&(uid, policy_id, subject.clone())) {
            Some(day) => *day != today,
            None => true,
        }
    }

    /// Record a successful notification firing for today.
    async fn record_notify(
        &self,
        uid: Uid,
        policy_id: PolicyId,
        subject: NotifySubject,
        now: chrono::DateTime<chrono::Utc>,
    ) {
        self.notify_seen
            .lock()
            .await
            .insert((uid, policy_id, subject), now.date_naive());
    }

    /// Deliver an app notification through the plugin registered for
    /// `uid` (its `NotifyUser` method). Returns false — the caller
    /// must not record the throttle — when no plugin is registered
    /// (drop: a notification with no session agent has no use) or
    /// the call fails, so the next evaluation retries.
    async fn notify_app_user(&self, uid: Uid, title: &str, body: &str) -> bool {
        let reg = self.platform.registry();
        let proxy = {
            let guard = reg.read().await;
            guard.focus_proxy_for_uid(uid)
        };
        let Some((uid, proxy)) = proxy else {
            warn!(?uid, "no plugin registered for app notification — dropping");
            return false;
        };
        let client = PluginManagerClient::new(uid, proxy);
        match client.notify_user(title, body).await {
            Ok(()) => true,
            Err(e) => {
                warn!(?uid, error = %e, "plugin NotifyUser failed — dropping app notification");
                false
            }
        }
    }

    /// Deliver a domain notification through the bridge registered
    /// for `uid` (its `NotifyUser` method). Returns false — the
    /// caller must not record the throttle — when no bridge is
    /// registered (drop) or the call fails, so the next evaluation
    /// retries.
    async fn notify_domain_user(&self, uid: Uid, title: &str, body: &str) -> bool {
        let entry = {
            let guard = self.bridge_registry.read().await;
            guard.domain_proxy_for_uid(uid)
        };
        let Some((_instance_id, proxy)) = entry else {
            warn!(
                ?uid,
                "no bridge registered for domain notification — dropping"
            );
            return false;
        };
        let client = BridgeManagerClient::new(uid, proxy);
        match client.notify_user(title, body).await {
            Ok(()) => true,
            Err(e) => {
                warn!(?uid, error = %e, "bridge NotifyUser failed — dropping domain notification");
                false
            }
        }
    }

    /// Category discriminants for (uid, app), cached until the owner
    /// invalidates. `None` on fetch error: the caller falls back to an
    /// empty category list for this evaluation only and must not cache
    /// the resulting policy resolution (its key omits categories).
    async fn cached_category_discriminants(
        &self,
        uid: Uid,
        app_id: i32,
        app_class: &AppClass,
    ) -> Option<Vec<i32>> {
        let key = (uid, app_id);
        if let Some(cached) = self.category_cache.lock().await.get(&key).cloned() {
            return Some(cached);
        }
        let resolved = match self
            .blocking_repo
            .resolve_category_discriminants(app_class, uid)
            .await
        {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(%app_class, error = %e, "Failed to fetch category discriminants");
                return None;
            }
        };
        self.category_cache
            .lock()
            .await
            .insert(key, resolved.clone());
        Some(resolved)
    }

    /// Schedule-resolved policies for an app, cached per
    /// (uid, app_id, day_mask, minute). Errors fall back to empty and
    /// are never cached; policy mutations invalidate per owner.
    /// `categories_reliable=false` (category fetch failed this call)
    /// also bars caching: the cache key omits categories, so a
    /// category-less resolution must never be served to a later,
    /// category-aware evaluation.
    async fn cached_policies_for_app(
        &self,
        uid: Uid,
        app_id: i32,
        app_class: &AppClass,
        category_discriminants: &[i32],
        categories_reliable: bool,
        schedule: ScheduleKey,
    ) -> Arc<Vec<Policy>> {
        let key = PolicyCacheKey {
            uid,
            app_id,
            schedule,
        };
        if let Some(cached) = self.policy_cache.lock().await.get(&key).cloned() {
            return cached;
        }
        let policies = match self
            .policy_repo
            .resolve_for_app(
                app_id,
                category_discriminants,
                uid,
                schedule.day_mask,
                schedule.minute_of_day,
            )
            .await
        {
            Ok(p) => {
                debug!(
                    %app_class, app_id, policy_count = p.len(),
                    day_mask = schedule.day_mask, minute_of_day = schedule.minute_of_day,
                    "evaluate_single_app: fetched policies"
                );
                Arc::new(p)
            }
            Err(e) => {
                tracing::warn!(%app_class, error = %e, "Failed to fetch policies");
                return Arc::new(Vec::new());
            }
        };
        if categories_reliable {
            self.policy_cache.lock().await.insert(key, policies.clone());
        }
        policies
    }

    /// Domain counterpart of [`Self::cached_policies_for_app`].
    async fn cached_policies_for_domain(
        &self,
        uid: Uid,
        domain: &DomainPattern,
        schedule: ScheduleKey,
    ) -> Arc<Vec<Policy>> {
        let key = DomainPolicyCacheKey {
            uid,
            domain: domain.clone(),
            schedule,
        };
        if let Some(cached) = self.domain_policy_cache.lock().await.get(&key).cloned() {
            return cached;
        }
        let policies = match self
            .policy_repo
            .resolve_for_domain(domain, uid, schedule.day_mask, schedule.minute_of_day)
            .await
        {
            Ok(p) => Arc::new(p),
            Err(e) => {
                tracing::warn!(%domain, error = %e, "Failed to fetch domain policies");
                return Arc::new(Vec::new());
            }
        };
        self.domain_policy_cache
            .lock()
            .await
            .insert(key, policies.clone());
        policies
    }

    async fn evaluate_single_app(
        &self,
        uid: Uid,
        app_class: &AppClass,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<Option<BlockedAppEntry>> {
        let app_id = {
            let cache = self.app_cache.lock().await;
            if let Some(&id) = cache.get(app_class) {
                id
            } else {
                // Cache miss — drop lock to avoid holding across ensure_app await.
                drop(cache);
                match self.blocking_repo.ensure_app(app_class).await {
                    Ok(id) => {
                        self.app_cache.lock().await.insert(app_class.clone(), id);
                        id
                    }
                    Err(e) => {
                        tracing::warn!(%app_class, error = %e, "Failed to upsert app");
                        return Ok(None);
                    }
                }
            }
        };

        let categories = self
            .cached_category_discriminants(uid, app_id, app_class)
            .await;
        let (category_discriminants, categories_reliable) = match categories {
            Some(c) => (c, true),
            None => (Vec::new(), false),
        };

        // Use actual wall-clock time for schedule resolution (day_mask, minute_of_day)
        // to avoid mocked-clock discrepancies in minute-granularity checks.
        let now_local = chrono::Utc::now();
        let minute_of_day = (now_local.hour() * 60 + now_local.minute()) as i32;
        let day_mask = 1i32 << now_local.weekday().num_days_from_sunday();
        let policies = self
            .cached_policies_for_app(
                uid,
                app_id,
                app_class,
                &category_discriminants,
                categories_reliable,
                ScheduleKey {
                    day_mask,
                    minute_of_day,
                },
            )
            .await;

        if policies.is_empty() {
            debug!(%app_class, app_id, "evaluate_single_app: no matching policies — unrestricted");
            return Ok(None);
        }

        let today = now.format("%Y-%m-%d").to_string();
        let usage_ms = match self
            .blocking_repo
            .get_today_usage(app_id, uid, &today)
            .await
        {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!(%app_class, error = %e, "Failed to fetch usage");
                0
            }
        };
        let usage_min = (usage_ms / 60000) as u64;
        let result = evaluate(policies.as_slice(), usage_min, now);

        debug!(
            %app_class,
            terminating = ?result.terminating,
            notifies = result.notifies.len(),
            "evaluate_single_app: evaluate() returned"
        );

        // Handle Notify effects (non-terminating) via the uid's
        // plugin, throttled to once per (uid, policy, app) per day.
        // The throttle is recorded only on delivery (see
        // `notify_app_user`), so a drop retries at the next evaluation.
        for (notify_id, _effect) in &result.notifies {
            let subject = NotifySubject::App(app_class.clone());
            if !self.notify_due(uid, *notify_id, &subject, now).await {
                continue;
            }
            let body = format!("{} has exceeded its usage threshold.", app_class);
            if self
                .notify_app_user(uid, "Usage limit reached", &body)
                .await
            {
                self.record_notify(uid, *notify_id, subject, now).await;
            }
        }

        // Handle terminating policy — only Block / TimeLimit produce an entry.
        if let Some((policy_id, ref effect)) = result.terminating {
            match effect {
                crate::policy::Effect::Block => {
                    return Ok(Some(BlockedAppEntry {
                        app_class: app_class.clone(),
                        policy_id,
                        reason: BlockReason::AppBlock,
                        blocked_since: now.timestamp_millis() as u64,
                    }));
                }
                crate::policy::Effect::TimeLimit { .. } => {
                    return Ok(Some(BlockedAppEntry {
                        app_class: app_class.clone(),
                        policy_id,
                        reason: BlockReason::AppTimeLimit,
                        blocked_since: now.timestamp_millis() as u64,
                    }));
                }
                crate::policy::Effect::Allow | crate::policy::Effect::Notify { .. } => {
                    // Allow = no-op; Notify already handled above.
                }
            }
        }
        Ok(None)
    }

    /// Flush one uid's open domain elapsed into closed usage, removing its
    /// tracking entry. Returns the previously focused domain, if any.
    async fn flush_current_domain(
        &mut self,
        uid: Uid,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<Option<DomainPattern>> {
        let Some(current) = self.current_domains.get(&uid).cloned() else {
            return Ok(None);
        };
        let elapsed = now.timestamp_millis() - current.start_millis;
        if elapsed > 0 {
            let item = ClosedDomainItem {
                date: now.format("%Y-%m-%d").to_string(),
                uid,
                domain: current.domain.as_str().to_string(),
                delta_ms: elapsed,
            };
            self.blocking_repo
                .batch_upsert_closed_domains(&[item])
                .await?;
        }
        self.current_domains.remove(&uid);
        Ok(Some(current.domain))
    }

    /// Flush every uid's open domain elapsed in one batch, restarting each
    /// tracking start at `now`. Returns the domains to re-evaluate.
    async fn flush_all_current_domains(
        &mut self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<Vec<(Uid, DomainPattern)>> {
        let now_millis = now.timestamp_millis();
        let date = now.format("%Y-%m-%d").to_string();
        let mut items = Vec::new();
        let mut targets = Vec::with_capacity(self.current_domains.len());
        for (uid, current) in &self.current_domains {
            let elapsed = now_millis - current.start_millis;
            if elapsed > 0 {
                items.push(ClosedDomainItem {
                    date: date.clone(),
                    uid: *uid,
                    domain: current.domain.as_str().to_string(),
                    delta_ms: elapsed,
                });
            }
            targets.push((*uid, current.domain.clone()));
        }
        if !items.is_empty() {
            self.blocking_repo
                .batch_upsert_closed_domains(&items)
                .await?;
        }
        for current in self.current_domains.values_mut() {
            current.start_millis = now_millis;
        }
        Ok(targets)
    }

    /// Flush one uid's open elapsed (single-item batch), then restart
    /// its tracking start at `now`; when `confirm` is set, also
    /// refresh `confirmed_millis` (a successful probe answer). Returns
    /// the tracked domain, if any.
    async fn flush_restart_current_domain(
        &mut self,
        uid: Uid,
        now: chrono::DateTime<chrono::Utc>,
        confirm: bool,
    ) -> anyhow::Result<Option<DomainPattern>> {
        let Some(current) = self.current_domains.get(&uid).cloned() else {
            return Ok(None);
        };
        let elapsed = now.timestamp_millis() - current.start_millis;
        if elapsed > 0 {
            let item = ClosedDomainItem {
                date: now.format("%Y-%m-%d").to_string(),
                uid,
                domain: current.domain.as_str().to_string(),
                delta_ms: elapsed,
            };
            self.blocking_repo
                .batch_upsert_closed_domains(&[item])
                .await?;
        }
        if let Some(entry) = self.current_domains.get_mut(&uid) {
            entry.start_millis = now.timestamp_millis();
            if confirm {
                entry.confirmed_millis = now.timestamp_millis();
            }
        }
        Ok(Some(current.domain))
    }

    async fn flush_restart_evaluate(
        &mut self,
        uid: Uid,
        now: chrono::DateTime<chrono::Utc>,
        confirm: bool,
    ) -> anyhow::Result<()> {
        let Some(domain) = self.flush_restart_current_domain(uid, now, confirm).await? else {
            return Ok(());
        };
        self.apply_domain_evaluation(uid, &domain, now).await
    }

    /// Seed tracking from a probe answer: flush any old domain's
    /// elapsed, start the probed domain at `now`, evaluate it.
    async fn seed_domain_from_probe(
        &mut self,
        uid: Uid,
        domain: DomainPattern,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        self.flush_current_domain(uid, now).await?;
        self.current_domains.insert(
            uid,
            CurrentDomain {
                domain: domain.clone(),
                start_millis: now.timestamp_millis(),
                confirmed_millis: now.timestamp_millis(),
            },
        );
        self.apply_domain_evaluation(uid, &domain, now).await
    }

    /// Whether the bridge instance captured at snapshot time is still
    /// the registered instance for `uid`.
    async fn domain_generation_current(&self, uid: Uid, instance_id: &PluginInstanceId) -> bool {
        let guard = self.bridge_registry.read().await;
        guard.instance_for_uid(uid).as_ref() == Some(instance_id)
    }

    /// Decide the action for one tick outcome: generation-check the
    /// captured instance before any probed outcome is applied. `None`
    /// outcomes (no probe was taken) always evaluate the tracked entry.
    async fn tick_action_for_outcome(
        &self,
        uid: Uid,
        snapshot: &DomainTickSnapshot,
        outcome: Option<ProbeOutcome>,
        now_millis: i64,
    ) -> TickAction {
        let Some(probe) = outcome else {
            return TickAction::EvaluateTracked;
        };
        let generation_ok = match &snapshot.instance_id {
            Some(instance_id) => self.domain_generation_current(uid, instance_id).await,
            None => true,
        };
        let age_ms = snapshot
            .tracked
            .as_ref()
            .map_or(i64::MAX, |t| now_millis - t.confirmed_millis);
        domain_tick_decision(
            age_ms,
            snapshot.tracked.as_ref().map(|t| &t.domain),
            probe,
            generation_ok,
        )
    }

    /// Apply one uid's tick outcome sequentially (`&mut self`),
    /// mirroring `evaluate_single_uid` for the app pass. Every
    /// non-discarded outcome flushed, seeded, or evaluated domain
    /// usage for the uid, so success emits `UsageUpdated` (mirroring
    /// the app tick); a discarded stale-generation outcome emits
    /// nothing — the live instance's tick will emit.
    async fn apply_domain_tick_outcome(
        &mut self,
        uid: Uid,
        snapshot: DomainTickSnapshot,
        outcome: Option<ProbeOutcome>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        let action = self
            .tick_action_for_outcome(uid, &snapshot, outcome, now.timestamp_millis())
            .await;
        let emits_usage_updated = !matches!(action, TickAction::DiscardStaleGeneration);
        match action {
            TickAction::EvaluateTracked => self.flush_restart_evaluate(uid, now, false).await,
            TickAction::ConfirmTracked => self.flush_restart_evaluate(uid, now, true).await,
            TickAction::SeedDomain(domain) => self.seed_domain_from_probe(uid, domain, now).await,
            TickAction::ForgetUnfocused => {
                self.handle_domain_unfocus(uid).await;
                Ok(())
            }
            TickAction::UnregisterAndForget => {
                if let Some(instance_id) = &snapshot.instance_id {
                    let connected = {
                        let mut reg = self.bridge_registry.write().await;
                        reg.unregister(instance_id);
                        // Post-call registry truth: a replacement
                        // bridge registered meanwhile keeps this true.
                        reg.contains_uid(&uid)
                    };
                    self.emit_transition(DaemonSignal::BridgeStatusChanged { uid, connected })
                        .await;
                }
                self.stop_domain_accrual(uid).await;
                Ok(())
            }
            TickAction::DiscardStaleGeneration => Ok(()),
        }?;
        if emits_usage_updated {
            self.emit_signal(DaemonSignal::UsageUpdated { uid });
        }
        Ok(())
    }

    /// Uids the domain tick must visit: registered bridges union
    /// tracked domains, sorted for deterministic application.
    async fn domain_tick_uids(&self) -> Vec<Uid> {
        let mut uids = self.bridge_registry.read().await.registered_uids();
        for uid in self.current_domains.keys() {
            if !uids.contains(uid) {
                uids.push(*uid);
            }
        }
        uids.sort_by_key(|uid| uid.0);
        uids.dedup();
        uids
    }

    /// Probe snapshot for `uid` from its captured generation, or
    /// `None` when no bridge is registered for it.
    async fn domain_probe_for(
        &self,
        uid: Uid,
        tracked: &Option<CurrentDomain>,
    ) -> Option<DomainTickProbe> {
        let entry = {
            let guard = self.bridge_registry.read().await;
            guard.domain_proxy_for_uid(uid)
        };
        let (instance_id, proxy) = entry?;
        Some(DomainTickProbe {
            uid,
            tracked: tracked.clone(),
            instance_id,
            proxy,
        })
    }

    /// Whether `uid`'s registered bridge pinged within the trust
    /// window. A stamp ahead of the enforcer clock (negative age,
    /// e.g. a wall-clock step) is not trusted as fresh.
    async fn bridge_ping_fresh(&self, uid: Uid, now_millis: i64) -> bool {
        let Some(last_ping) = self
            .bridge_registry
            .read()
            .await
            .last_ping_millis_for_uid(uid)
        else {
            return false;
        };
        (0..=TRACKED_DOMAIN_MAX_AGE_MS).contains(&(now_millis - last_ping))
    }

    /// Split tick uids into fresh-tracked entries (evaluate without a
    /// probe), uids needing a probe, and forget targets. A fresh
    /// bridge ping short-circuits before probing: tracked entries
    /// join the fresh targets, untracked uids are skipped entirely
    /// (the bridge is alive and currently unfocused — nothing to seed
    /// or unregister). A stale tracked entry with no registered
    /// bridge (no probe possible) becomes a forget target instead of
    /// fail-open evaluation: with no live bridge left to confirm
    /// focus, trusting the stale entry would accrue indefinitely for
    /// a bridge that is gone, so the tick forgets it with unfocus
    /// semantics. Registered-but-probe-failed uids keep the separate
    /// unregister-and-forget path.
    async fn snapshot_domain_ticks(
        &self,
        now_millis: i64,
    ) -> (
        Vec<(Uid, DomainPattern)>,
        Vec<DomainTickProbe>,
        Vec<(Uid, CurrentDomain)>,
    ) {
        let mut fresh_targets = Vec::new();
        let mut probes = Vec::new();
        let mut forget_targets = Vec::new();
        for uid in self.domain_tick_uids().await {
            let tracked = self.current_domains.get(&uid).cloned();
            match tracked {
                Some(tracked)
                    if now_millis - tracked.confirmed_millis <= TRACKED_DOMAIN_MAX_AGE_MS =>
                {
                    fresh_targets.push((uid, tracked.domain));
                }
                tracked => {
                    if self.bridge_ping_fresh(uid, now_millis).await {
                        if let Some(tracked) = tracked {
                            fresh_targets.push((uid, tracked.domain));
                        }
                    } else {
                        match self.domain_probe_for(uid, &tracked).await {
                            Some(probe) => probes.push(probe),
                            None => {
                                if let Some(tracked) = tracked {
                                    forget_targets.push((uid, tracked));
                                }
                            }
                        }
                    }
                }
            }
        }
        (fresh_targets, probes, forget_targets)
    }

    /// Minute-tick domain pass: batch-flush open elapsed for all
    /// tracked domains (G2 behavior, confirmed timestamps untouched),
    /// probe stale/untracked uids in parallel, apply outcomes
    /// sequentially, then evaluate fresh tracked domains. Catches
    /// TimeLimit expiry and silently changed/dead bridges. Probed
    /// outcomes emit `UsageUpdated` in `apply_domain_tick_outcome`;
    /// fresh tracked entries emit here after evaluation. A uid the
    /// preceding app tick in the same Flush already emitted for may
    /// emit a second time — accepted (no dedupe across the two
    /// passes): the GUI generation guard discards the stale fetch.
    async fn evaluate_domains_and_enforce(
        &mut self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        self.flush_all_current_domains(now).await?;
        let (fresh_targets, probes, forget_targets) =
            self.snapshot_domain_ticks(now.timestamp_millis()).await;
        let outcomes = probe_domain_ticks(probes).await;
        for (probe, outcome) in outcomes {
            let snapshot = DomainTickSnapshot {
                tracked: probe.tracked,
                instance_id: Some(probe.instance_id),
            };
            self.apply_domain_tick_outcome(probe.uid, snapshot, Some(outcome), now)
                .await?;
        }
        // Stale tracked entry with no bridge to probe: feed the
        // unfocused outcome through the same decision path as a probe
        // answer, so `domain_tick_decision` stays the single source
        // mapping stale-tracked outcomes to ForgetUnfocused.
        for (uid, tracked) in forget_targets {
            let snapshot = DomainTickSnapshot {
                tracked: Some(tracked),
                instance_id: None,
            };
            self.apply_domain_tick_outcome(uid, snapshot, Some(ProbeOutcome::Unfocused), now)
                .await?;
        }
        for (uid, domain) in &fresh_targets {
            self.apply_domain_evaluation(*uid, domain, now).await?;
            self.emit_signal(DaemonSignal::UsageUpdated { uid: *uid });
        }
        Ok(())
    }

    /// Open elapsed for `uid`'s current domain when it equals `domain`.
    fn domain_open_elapsed_ms(&self, uid: Uid, domain: &DomainPattern, now_ms: i64) -> i64 {
        match self.current_domains.get(&uid) {
            Some(current) if current.domain == *domain => (now_ms - current.start_millis).max(0),
            _ => 0,
        }
    }

    /// Remove a blocked-domain entry; returns it when one was present.
    async fn clear_blocked_domain(
        &self,
        uid: Uid,
        domain: &DomainPattern,
    ) -> Option<BlockedDomainEntry> {
        self.blocked_domains
            .write()
            .await
            .entry(uid)
            .or_default()
            .remove(domain)
    }

    /// Evaluate one domain for a uid; mirror of `evaluate_single_app`.
    async fn evaluate_single_domain(
        &self,
        uid: Uid,
        domain: &DomainPattern,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<Option<BlockedDomainEntry>> {
        let now_local = chrono::Utc::now();
        let minute_of_day = (now_local.hour() * 60 + now_local.minute()) as i32;
        let day_mask = 1i32 << now_local.weekday().num_days_from_sunday();
        let policies = self
            .cached_policies_for_domain(
                uid,
                domain,
                ScheduleKey {
                    day_mask,
                    minute_of_day,
                },
            )
            .await;
        if policies.is_empty() {
            return Ok(None);
        }
        let today = now.format("%Y-%m-%d").to_string();
        let db_usage_ms = match self
            .blocking_repo
            .get_today_domain_usage(uid, domain.as_str(), &today)
            .await
        {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!(%domain, error = %e, "Failed to fetch domain usage");
                0
            }
        };
        let usage_ms =
            db_usage_ms + self.domain_open_elapsed_ms(uid, domain, now.timestamp_millis());
        let result = evaluate(policies.as_slice(), (usage_ms / 60000) as u64, now);
        for (notify_id, _effect) in &result.notifies {
            let subject = NotifySubject::Domain(domain.clone());
            if !self.notify_due(uid, *notify_id, &subject, now).await {
                continue;
            }
            let body = format!("{} has exceeded its usage threshold.", domain);
            if self
                .notify_domain_user(uid, "Usage limit reached", &body)
                .await
            {
                self.record_notify(uid, *notify_id, subject, now).await;
            }
        }
        if let Some((policy_id, ref effect)) = result.terminating {
            match effect {
                crate::policy::Effect::Block => {
                    return Ok(Some(BlockedDomainEntry {
                        domain: domain.clone(),
                        policy_id,
                        reason: BlockReason::DomainBlock,
                        blocked_since: now.timestamp_millis() as u64,
                    }));
                }
                crate::policy::Effect::TimeLimit { .. } => {
                    return Ok(Some(BlockedDomainEntry {
                        domain: domain.clone(),
                        policy_id,
                        reason: BlockReason::DomainTimeLimit,
                        blocked_since: now.timestamp_millis() as u64,
                    }));
                }
                crate::policy::Effect::Allow | crate::policy::Effect::Notify { .. } => {}
            }
        }
        Ok(None)
    }

    /// Apply one domain evaluation to the blocked map, emitting
    /// `DomainBlocked` only on transitions; mirror of `evaluate_and_apply`.
    async fn apply_domain_evaluation(
        &self,
        uid: Uid,
        domain: &DomainPattern,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        match self.evaluate_single_domain(uid, domain, now).await? {
            Some(entry) => {
                let reason = entry.reason;
                let was_new = self
                    .blocked_domains
                    .write()
                    .await
                    .entry(uid)
                    .or_default()
                    .insert(domain.clone(), entry)
                    .is_none();
                if was_new {
                    info!(?uid, %domain, ?reason, "NEW domain block — emitting DomainBlocked {{blocked: true}}");
                    self.emit_transition(DaemonSignal::DomainBlocked {
                        uid,
                        domain: domain.clone(),
                        blocked: true,
                        reason,
                    })
                    .await;
                }
            }
            None => {
                if let Some(removed) = self.clear_blocked_domain(uid, domain).await {
                    info!(?uid, %domain, "domain unblocked — emitting DomainBlocked {{blocked: false}}");
                    self.emit_transition(DaemonSignal::DomainBlocked {
                        uid,
                        domain: domain.clone(),
                        blocked: false,
                        reason: removed.reason,
                    })
                    .await;
                }
            }
        }
        Ok(())
    }

    async fn handle_policy_mutation(
        &mut self,
        owner_id: Uid,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        // Invalidate first: every re-evaluation below must read the
        // mutated rows, never the pre-mutation cache.
        self.invalidate_caches_for(owner_id).await;
        if let Some(current) = self.current_domains.get(&owner_id).cloned()
            && let Err(e) = self
                .apply_domain_evaluation(owner_id, &current.domain, now)
                .await
        {
            error!(error = %e, "Domain re-evaluation after policy mutation failed");
        }
        self.reevaluate_focused_app(owner_id, now).await
    }

    /// Re-evaluate the owner's currently focused app after a policy change.
    async fn reevaluate_focused_app(
        &self,
        owner_id: Uid,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        let reg = self.platform.registry();
        let proxy = {
            let guard = reg.read().await;
            guard.focus_proxy_for_uid(owner_id)
        };
        let Some((uid, proxy)) = proxy else {
            return Ok(());
        };
        let client = PluginManagerClient::new(uid, proxy);
        let focused = client.current_focus().await;
        let Some(event) = focused else {
            reg.write().await.unregister_by_uid(owner_id);
            self.forget_focus(owner_id).await;
            return Ok(());
        };
        let Some(app_class) = event.app_class() else {
            self.forget_focus(owner_id).await;
            return Ok(());
        };
        self.remember_focus(owner_id, app_class, now.timestamp_millis())
            .await;

        match self.evaluate_single_app(owner_id, app_class, now).await? {
            Some(entry) => {
                let reason = entry.reason;
                let was_new = self
                    .blocked_apps
                    .write()
                    .await
                    .entry(owner_id)
                    .or_default()
                    .insert(app_class.clone(), entry)
                    .is_none();
                if was_new {
                    self.emit_transition(DaemonSignal::AppBlocked {
                        uid: owner_id,
                        app_class: app_class.clone(),
                        blocked: true,
                        reason,
                    })
                    .await;
                }
            }
            None => {
                if self
                    .blocked_apps
                    .write()
                    .await
                    .entry(owner_id)
                    .or_default()
                    .remove(app_class)
                    .is_some()
                {
                    self.emit_transition(DaemonSignal::AppBlocked {
                        uid: owner_id,
                        app_class: app_class.clone(),
                        blocked: false,
                        reason: BlockReason::AppBlock,
                    })
                    .await;
                }
            }
        }
        Ok(())
    }

    async fn maybe_midnight_reset(&mut self) -> anyhow::Result<()> {
        let now_utc = chrono::Utc::now();
        let today = now_utc.date_naive();
        if let Some(last) = self.last_midnight_reset
            && last >= today
        {
            return Ok(());
        }
        // Only perform the reset if we have a prior record (i.e. this is not
        // the very first check after actor start).
        if self.last_midnight_reset.is_some() {
            self.midnight_reset().await?;
        }
        self.last_midnight_reset = Some(today);
        Ok(())
    }

    /// Remove all time-limit-based blocks (daily resets) and emit
    /// `AppBlocked` with `blocked: false` for each removed entry.
    ///
    /// Hard blocks (`AppBlock`, `CategoryBlock`) are permanent and survive
    /// midnight rollover.
    async fn midnight_reset(&mut self) -> anyhow::Result<()> {
        // Collect transitions under the map locks, emit after dropping
        // them: sending under a lock while awaiting channel capacity
        // would stall every blocked-map reader.
        let mut transitions: Vec<DaemonSignal> = Vec::new();
        {
            let mut blocks = self.blocked_apps.write().await;
            for (uid, apps) in blocks.iter_mut() {
                apps.retain(|_app_class, entry| {
                    if matches!(
                        entry.reason,
                        BlockReason::AppBlock | BlockReason::CategoryBlock
                    ) {
                        true
                    } else {
                        // Time-limit blocks — daily, reset.
                        transitions.push(DaemonSignal::AppBlocked {
                            uid: *uid,
                            app_class: entry.app_class.clone(),
                            blocked: false,
                            reason: entry.reason,
                        });
                        false
                    }
                });
            }
        }

        // Domains mirror apps: the tick flush already restarted open
        // tracking, so only clear daily time-limit blocks here, keeping
        // hard domain blocks.
        {
            let mut domain_blocks = self.blocked_domains.write().await;
            for (uid, domains) in domain_blocks.iter_mut() {
                domains.retain(|_domain, entry| {
                    if matches!(entry.reason, BlockReason::DomainBlock) {
                        true
                    } else {
                        transitions.push(DaemonSignal::DomainBlocked {
                            uid: *uid,
                            domain: entry.domain.clone(),
                            blocked: false,
                            reason: entry.reason,
                        });
                        false
                    }
                });
            }
        }

        // Schedule-minute policy caches are day-scoped by construction;
        // clear them so superseded minute keys cannot accumulate for
        // the daemon's lifetime (categories are keyed by app, stable).
        self.policy_cache.lock().await.clear();
        self.domain_policy_cache.lock().await.clear();

        for signal in transitions {
            self.emit_transition(signal).await;
        }
        Ok(())
    }
}
