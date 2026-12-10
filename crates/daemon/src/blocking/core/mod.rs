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
use tracing::{debug, error, info};

use wellbeing_core::*;

use super::data::BlockingRepo;
use crate::platform::linux::ManagerClient;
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

    /// Send a state-transition signal (`AppBlocked`/`DomainBlocked`).
    /// Transitions are emitted once (`was_new` guards) and never
    /// re-sent, so dropping one would desync consumers until an
    /// unrelated refetch: try first, then await capacity instead.
    /// Callers must not hold a map lock across this await.
    async fn emit_transition(&self, signal: DaemonSignal) {
        match self.signal_tx.try_send(signal) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(signal)) => {
                let _ = self.signal_tx.send(signal).await;
            }
        }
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
        if let Some(tracked) = self.tracked_focus(uid).await
            && now.timestamp_millis() - tracked.confirmed_millis <= TRACKED_FOCUS_MAX_AGE_MS
        {
            let app_class = &tracked.app_class;
            debug!(?uid, %app_class, "evaluate_and_enforce: evaluating tracked focused app");
            self.evaluate_and_apply(uid, app_class, now).await?;
            self.emit_signal(DaemonSignal::UsageUpdated { uid });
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

        let client = ManagerClient::new(uid, proxy);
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

        // Handle Notify effects (non-terminating) — fire-and-forget,
        // throttled to once per (uid, policy, app) per day.
        for (notify_id, _effect) in &result.notifies {
            let subject = NotifySubject::App(app_class.clone());
            if !self.notify_due(uid, *notify_id, &subject, now).await {
                continue;
            }
            let body = format!("{} has exceeded its usage threshold.", app_class);
            match self.platform.notify("Usage limit reached", &body).await {
                Ok(()) => self.record_notify(uid, *notify_id, subject, now).await,
                Err(e) => {
                    tracing::warn!(%app_class, error = %e, "Failed to send notification")
                }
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

    /// Minute-tick domain pass: flush open elapsed, then re-evaluate each
    /// currently focused domain (catches TimeLimit expiry while browsing).
    async fn evaluate_domains_and_enforce(
        &mut self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        let targets = self.flush_all_current_domains(now).await?;
        // Parallel per-uid evaluation, mirroring the app tick pass.
        let mut futures: FuturesUnordered<_> = targets
            .iter()
            .map(|(uid, domain)| self.apply_domain_evaluation(*uid, domain, now))
            .collect();
        while let Some(result) = futures.next().await {
            result?;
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
            match self.platform.notify("Usage limit reached", &body).await {
                Ok(()) => self.record_notify(uid, *notify_id, subject, now).await,
                Err(e) => tracing::warn!(%domain, error = %e, "Failed to send notification"),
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
        let client = ManagerClient::new(uid, proxy);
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
