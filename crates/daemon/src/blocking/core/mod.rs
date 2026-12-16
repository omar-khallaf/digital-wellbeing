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
use crate::platform::linux::{BridgeManagerClient, PluginManagerClient};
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
    /// while it was down), so the actor clears it; the new instance's
    /// registration resync (full state re-emitted on register-reply)
    /// re-seeds tracked focus from its signals.
    PluginRegistered { uid: Uid },
    /// A bridge (re-)registered for the given user. Tracked domain
    /// from any previous bridge instance is stale (the focused tab
    /// may have changed while it was down), so the actor flushes and
    /// clears it; the new instance's registration resync re-seeds
    /// tracked domain from its signals. The blocked-domain map is
    /// left intact, mirroring `forget_focus`: a still-blocked domain
    /// is not re-pushed to the new bridge (emission is
    /// transition-only) until the next evaluation transition or
    /// navigation.
    BridgeRegistered { uid: Uid },
}

/// In-memory focused-domain tracking for one uid (bridge events only;
/// domain usage is accumulated from elapsed time, not the app event log).
#[derive(Debug, Clone)]
pub(crate) struct CurrentDomain {
    pub(crate) domain: DomainPattern,
    pub(crate) start_millis: i64,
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

/// Last-known focused app for a uid. `title`/`blocked` record the
/// exact Focus/Block payload last seen so an identical repeat can
/// be coalesced in `handle_event` (`blocked` is true when the last
/// event was a Block).
#[derive(Clone)]
struct TrackedFocus {
    app_class: AppClass,
    title: WindowTitle,
    blocked: bool,
}

/// Maximum elapsed a single flush may credit as usage. Normal
/// per-minute ticks flush ~60s; a longer single-flush gap (system
/// suspend/freeze, clock step) credits at most this window instead
/// of the whole gap.
const MAX_FLUSH_CREDIT_MS: i64 = 5 * 60_000;

/// Upper bound for the minute-keyed policy caches: at/above this
/// many entries the whole cache is cleared before the next insert,
/// so a full day of distinct minute keys cannot grow unbounded.
/// Below the cap, behavior is unchanged.
const MAX_POLICY_CACHE_ENTRIES: usize = 8192;

/// Elapsed between `start_millis` and `now_millis`, clamped to
/// `[0, MAX_FLUSH_CREDIT_MS]` for crediting usage.
fn capped_elapsed(start_millis: i64, now_millis: i64) -> i64 {
    (now_millis - start_millis).clamp(0, MAX_FLUSH_CREDIT_MS)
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
    /// Bridge registry shared with the D-Bus interface; the minute
    /// tick reads registration only (tracked domains are trusted
    /// while their bridge is registered).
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
    /// (re-)registration. The minute tick evaluates this entry while
    /// present; death is detected by owner-watch synthesis, not by
    /// re-querying the plugin.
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
        // Domain elapsed is credited inside the same flush transaction
        // (one commit per tick); tracking starts reset only after the
        // commit succeeds, so a failed flush retains the elapsed
        // (`capped_elapsed` bounds the credit on retry).
        let now_millis = now.timestamp_millis();
        let date = now.format("%Y-%m-%d").to_string();
        let domain_items: Vec<ClosedDomainItem> = self
            .current_domains
            .iter()
            .filter_map(|(uid, current)| {
                let elapsed = capped_elapsed(current.start_millis, now_millis);
                (elapsed > 0).then(|| ClosedDomainItem {
                    date: date.clone(),
                    uid: *uid,
                    domain: current.domain.as_str().to_string(),
                    delta_ms: elapsed,
                })
            })
            .collect();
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
            .flush_with_deltas(&events, &all_uids, &domain_items, now, &mut cache)
            .await;
        {
            let mut guard = self.app_cache.lock().await;
            for (app_class, id) in cache {
                guard.entry(app_class).or_insert(id);
            }
        }
        result?;
        for current in self.current_domains.values_mut() {
            current.start_millis = now_millis;
        }
        Ok(())
    }

    /// Record `uid`'s focused app (Focus/Block event receipt, or a
    /// plugin answer on policy-mutation re-evaluation).
    async fn remember_focus(
        &self,
        uid: Uid,
        app_class: &AppClass,
        title: &WindowTitle,
        blocked: bool,
    ) {
        self.current_apps.lock().await.insert(
            uid,
            TrackedFocus {
                app_class: app_class.clone(),
                title: title.clone(),
                blocked,
            },
        );
    }

    /// Forget `uid`'s tracked focus (Unfocus/Idle/LogOut/Locked/Power,
    /// plugin (re-)registration, dead-plugin cleanup).
    async fn forget_focus(&self, uid: Uid) {
        self.current_apps.lock().await.remove(&uid);
    }

    /// Tracked focus for `uid`, if any Focus/Block event was seen and
    /// not since cleared. Presence alone is the trust condition: the
    /// tick never re-queries the plugin for state.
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

    /// Evaluate one UID's tracked focus and enforce policies. Used
    /// by [`evaluate_and_enforce`] for the per-UID tick fan-out.
    /// Tracked focus (set from Focus/Block events, cleared by
    /// unfocus-class events, (re-)registration, and owner-watch
    /// death synthesis) is trusted while present, at any age; an
    /// untracked uid skips silently — state is seeded by the
    /// registration resync and maintained by signals, so the tick
    /// makes no client state-query calls.
    async fn evaluate_single_uid(
        &self,
        uid: Uid,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        let Some(tracked) = self.tracked_focus(uid).await else {
            return Ok(());
        };
        let app_class = &tracked.app_class;
        debug!(?uid, %app_class, "evaluate_and_enforce: evaluating tracked focused app");
        self.evaluate_and_apply(uid, app_class, now).await?;
        self.emit_signal(DaemonSignal::UsageUpdated { uid });
        Ok(())
    }

    /// Evaluate a specific app for a uid and apply the result to blocked_apps.
    /// Emits AppBlocked signals as needed.
    /// Used by handle_event (with event payload data) and evaluate_and_enforce
    /// (with tracked-focus data).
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
            let mut cache = self.policy_cache.lock().await;
            if cache.len() >= MAX_POLICY_CACHE_ENTRIES {
                cache.clear();
            }
            cache.insert(key, policies.clone());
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
        let mut cache = self.domain_policy_cache.lock().await;
        if cache.len() >= MAX_POLICY_CACHE_ENTRIES {
            cache.clear();
        }
        cache.insert(key, policies.clone());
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
        let elapsed = capped_elapsed(current.start_millis, now.timestamp_millis());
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

    /// Flush every uid's open domain elapsed in one standalone batch,
    /// restarting each tracking start at `now`. Returns the domains to
    /// re-evaluate. The minute tick credits domains inside the flush
    /// transaction in `flush_buffer`; this autocommit path remains for
    /// the shutdown handler.
    async fn flush_all_current_domains(
        &mut self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<Vec<(Uid, DomainPattern)>> {
        let now_millis = now.timestamp_millis();
        let date = now.format("%Y-%m-%d").to_string();
        let mut items = Vec::new();
        let mut targets = Vec::with_capacity(self.current_domains.len());
        for (uid, current) in &self.current_domains {
            let elapsed = capped_elapsed(current.start_millis, now_millis);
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

    /// Minute-tick domain pass. The Flush handler's preceding
    /// `flush_buffer` has already credited open domain elapsed inside
    /// the flush transaction, so evaluation below reads committed
    /// usage. Per tick uid: a tracked domain whose bridge is still
    /// registered is trusted at any age and evaluated; a tracked
    /// domain with no registered bridge is forgotten with unfocus
    /// semantics (with no live bridge, trusting it would accrue
    /// indefinitely for a bridge that is gone); an untracked uid is
    /// a silent no-op — state is seeded by the registration resync
    /// and maintained by bridge signals, so the tick makes no
    /// client state-query calls. Evaluated and forgotten uids emit
    /// `UsageUpdated`. A uid the preceding app tick in the same
    /// Flush already emitted for may emit a second time — accepted
    /// (no dedupe across the two passes): the GUI generation guard
    /// discards the stale fetch.
    async fn evaluate_domains_and_enforce(
        &mut self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        for uid in self.domain_tick_uids().await {
            let Some(tracked) = self.current_domains.get(&uid).cloned() else {
                continue;
            };
            if self.bridge_registry.read().await.contains_uid(&uid) {
                self.apply_domain_evaluation(uid, &tracked.domain, now)
                    .await?;
            } else {
                self.handle_domain_unfocus(uid).await;
            }
            self.emit_signal(DaemonSignal::UsageUpdated { uid });
        }
        Ok(())
    }

    /// Open elapsed for `uid`'s current domain when it equals `domain`,
    /// capped like a flush credit so a long un-flushed gap cannot
    /// credit more toward a limit than the eventual flush would persist.
    fn domain_open_elapsed_ms(&self, uid: Uid, domain: &DomainPattern, now_ms: i64) -> i64 {
        match self.current_domains.get(&uid) {
            Some(current) if current.domain == *domain => {
                capped_elapsed(current.start_millis, now_ms)
            }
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
        let (app_class, title, blocked) = match &event {
            PlatformEvent::Focus {
                app_class, title, ..
            } => (app_class, title, false),
            PlatformEvent::Block {
                app_class, title, ..
            } => (app_class, title, true),
            PlatformEvent::Unfocus { .. }
            | PlatformEvent::Idle { .. }
            | PlatformEvent::Resume { .. }
            | PlatformEvent::LogOut { .. }
            | PlatformEvent::Locked { .. }
            | PlatformEvent::PowerEvent { .. }
            | PlatformEvent::DomainFocus { .. }
            | PlatformEvent::DomainUnfocus { .. } => {
                self.forget_focus(owner_id).await;
                return Ok(());
            }
        };
        self.remember_focus(owner_id, app_class, title, blocked)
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
