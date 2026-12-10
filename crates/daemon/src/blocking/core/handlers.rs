//! Event handlers for [`EnforcerActor`].
//!
//! Every [`PlatformEvent`] is buffered as-is.  Focus/Block payloads update
//! the enforcer's tracked last-known focus per uid (cleared by
//! Unfocus/Idle/LogOut/Locked/Power events); dedup (coalescing consecutive
//! identical Focus events) is the plugin's responsibility.
//!
//! On every `Focus`/`Block` event, the event's own payload is used directly
//! for evaluation instead of re-querying the plugin's `GetFocusState` D-Bus
//! method. This avoids a timing race where the compositor could switch
//! focus between signal receipt and method call. The periodic minute-ticker
//! (`evaluate_and_enforce`) evaluates the tracked focus when known and
//! falls back to `GetFocusState` only for uids with no tracked focus
//! (actor start, before any event).

use tracing::{error, warn};
use wellbeing_core::{DomainPattern, Uid};

use crate::platform::PlatformEvent;
use crate::signal::DaemonSignal;

use super::{CurrentDomain, EnforcerActor};

impl<P: crate::platform::Platform, C: wellbeing_core::Clock> EnforcerActor<P, C> {
    pub async fn handle_event(&mut self, event: PlatformEvent) {
        // Domain events drive in-memory domain tracking only; they are
        // never written to the app event log (no new event-log schema).
        match &event {
            PlatformEvent::DomainFocus { uid, domain } => {
                let (uid, domain) = (*uid, domain.clone());
                return self.handle_domain_focus(uid, domain).await;
            }
            PlatformEvent::DomainUnfocus { uid } => {
                let uid = *uid;
                return self.handle_domain_unfocus(uid).await;
            }
            _ => {}
        }

        let should_evaluate = matches!(
            event,
            PlatformEvent::Focus { .. } | PlatformEvent::Block { .. }
        );

        let uid = event.uid();
        // Tracked-focus lifecycle: Focus/Block set it; close-class
        // events clear it. Resume and domain events leave it intact.
        match &event {
            PlatformEvent::Focus { app_class, uid, .. }
            | PlatformEvent::Block { app_class, uid, .. } => {
                self.remember_focus(*uid, app_class, self.clock.now().timestamp_millis())
                    .await;
            }
            PlatformEvent::Unfocus { uid }
            | PlatformEvent::Idle { uid }
            | PlatformEvent::LogOut { uid }
            | PlatformEvent::Locked { uid }
            | PlatformEvent::PowerEvent { uid, .. } => {
                self.forget_focus(*uid).await;
            }
            // Resume keeps the tracked focus (the pre-idle app is
            // still focused after unlock); domain events return
            // earlier and never reach this match.
            PlatformEvent::Resume { .. }
            | PlatformEvent::DomainFocus { .. }
            | PlatformEvent::DomainUnfocus { .. } => {}
        }

        // Evaluate by reference before buffering (the event is not
        // persisted until flush either way), avoiding an app_class clone.
        if should_evaluate
            && let Some(app_class) = event.app_class()
            && let Err(e) = self
                .evaluate_and_apply(uid, app_class, self.clock.now())
                .await
        {
            warn!(error = %e, "Per-event evaluation failed");
        }

        self.event_buffer.push(event, self.clock.now());
        if self.event_buffer.len() >= 100
            && let Err(e) = self.flush_buffer().await
        {
            error!(error = %e, "Count-triggered flush failed");
        }
    }

    /// Bridge focus: flush the previous domain's elapsed usage, start
    /// tracking the new domain, then evaluate it for this uid.
    async fn handle_domain_focus(&mut self, uid: Uid, domain: DomainPattern) {
        let now = self.clock.now();
        if let Err(e) = self.flush_current_domain(uid, now).await {
            error!(error = %e, ?uid, "domain focus: failed to flush previous domain usage");
        }
        self.current_domains.insert(
            uid,
            CurrentDomain {
                domain: domain.clone(),
                start_millis: now.timestamp_millis(),
            },
        );
        if let Err(e) = self.apply_domain_evaluation(uid, &domain, now).await {
            warn!(error = %e, ?uid, %domain, "domain focus evaluation failed");
        }
    }

    /// Bridge unfocus: flush elapsed usage, clear tracking, and remove
    /// any blocked entry for the previously focused domain.
    async fn handle_domain_unfocus(&mut self, uid: Uid) {
        let now = self.clock.now();
        let previous = match self.flush_current_domain(uid, now).await {
            Ok(previous) => previous,
            Err(e) => {
                error!(error = %e, ?uid, "domain unfocus: failed to flush domain usage");
                self.current_domains
                    .remove(&uid)
                    .map(|current| current.domain)
            }
        };
        let Some(domain) = previous else {
            return;
        };
        if let Some(entry) = self.clear_blocked_domain(uid, &domain).await {
            self.emit_transition(DaemonSignal::DomainBlocked {
                uid,
                domain,
                blocked: false,
                reason: entry.reason,
            })
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use wellbeing_core::{
        AppClass, BlockReason, Clock, DomainPattern, Effect, PolicyInput, TargetType, Uid,
    };

    use super::super::InternalEvent;
    use crate::blocking::test_support::MockPlatform;
    use crate::platform::PlatformEvent;
    use crate::signal::DaemonSignal;
    use crate::store::DbPool;

    type TestActor = crate::blocking::EnforcerActor<MockPlatform, wellbeing_core::VirtualClock>;

    fn domain_input(pattern: &str, effect: Effect, priority: i64, limit: i64) -> PolicyInput {
        PolicyInput {
            name: format!("policy-{pattern}"),
            effect,
            target_type: TargetType::Domain,
            app_class: AppClass::new("unknown").unwrap(),
            category_name: String::new(),
            domain_pattern: DomainPattern::new(pattern).unwrap(),
            priority,
            time_limit_minutes: limit,
            schedule_json: "[]".into(),
        }
    }

    async fn create_domain_policy(
        actor: &TestActor,
        pattern: &str,
        effect: Effect,
        priority: i64,
        limit: i64,
    ) -> i64 {
        actor
            .policy_repo
            .create(
                domain_input(pattern, effect, priority, limit),
                Uid(1000),
                Uid(1000),
            )
            .await
            .expect("create domain policy")
    }

    fn domain_signals(
        rx: &mut tokio::sync::mpsc::Receiver<DaemonSignal>,
    ) -> Vec<(Uid, DomainPattern, bool, BlockReason)> {
        let mut out = Vec::new();
        while let Ok(signal) = rx.try_recv() {
            if let DaemonSignal::DomainBlocked {
                uid,
                domain,
                blocked,
                reason,
            } = signal
            {
                out.push((uid, domain, blocked, reason));
            }
        }
        out
    }

    async fn closed_domain_millis(pool: &DbPool, domain: &str) -> i64 {
        let conn = pool.client().await.expect("client");
        let mut result = conn
            .query(
                "SELECT closed_millis FROM daily_usage_by_domain \
                 WHERE user_id = 1000 AND domain = ?1",
                (domain,),
            )
            .await
            .expect("query domain usage");
        match result.next().await.expect("row") {
            Some(row) => row.get(0).expect("closed_millis"),
            None => 0,
        }
    }

    fn focus(domain: &str) -> PlatformEvent {
        PlatformEvent::DomainFocus {
            uid: Uid(1000),
            domain: DomainPattern::new(domain).unwrap(),
        }
    }

    #[tokio::test]
    async fn test_handle_event_buffers_event() {
        let (_tmp, _pool, mut actor, _rx, _blocked) = crate::blocking::test_support::setup().await;
        let uid = Uid(1000);
        let app_class = AppClass::new("firefox").unwrap();

        let event = PlatformEvent::Focus {
            app_class: app_class.clone(),
            title: wellbeing_core::WindowTitle::new("test"),
            uid,
        };
        actor.handle_event(event).await;

        assert_eq!(actor.event_buffer.len(), 1);
    }

    #[tokio::test]
    async fn domain_focus_on_blocked_domain_populates_map_and_signals() {
        // Given a Block policy for example.com.
        let (_tmp, _pool, mut actor, mut rx, blocked_domains) =
            crate::blocking::test_support::setup().await;
        let policy_id = create_domain_policy(&actor, "example.com", Effect::Block, 100, 0).await;

        // When a subdomain is focused, Then the focused domain is blocked
        // in the shared map and a blocked:true signal is emitted.
        actor.handle_event(focus("www.example.com")).await;

        let blocks = blocked_domains.read().await;
        let entry = blocks
            .get(&Uid(1000))
            .and_then(|per_user| per_user.get(&DomainPattern::new("www.example.com").unwrap()))
            .expect("blocked entry for focused domain");
        assert_eq!(entry.policy_id.0, policy_id);
        assert_eq!(entry.reason, BlockReason::DomainBlock);
        drop(blocks);

        let signals = domain_signals(&mut rx);
        assert_eq!(signals.len(), 1);
        assert!(signals[0].2);
        assert_eq!(signals[0].3, BlockReason::DomainBlock);
    }

    #[tokio::test]
    async fn domain_focus_with_allow_policy_has_no_entry_or_signal() {
        // Given Allow at higher priority than Block for the same domain.
        let (_tmp, _pool, mut actor, mut rx, blocked_domains) =
            crate::blocking::test_support::setup().await;
        create_domain_policy(&actor, "example.com", Effect::Block, 100, 0).await;
        create_domain_policy(&actor, "example.com", Effect::Allow, 10, 0).await;

        // When the domain is focused, Then Allow wins: no entry, no signal.
        actor.handle_event(focus("www.example.com")).await;

        let blocks = blocked_domains.read().await;
        assert!(
            blocks
                .get(&Uid(1000))
                .is_none_or(|per_user| per_user.is_empty())
        );
        drop(blocks);
        assert!(domain_signals(&mut rx).is_empty());
    }

    #[tokio::test]
    async fn domain_focus_switch_flushes_closed_usage_row() {
        // Given focused example.com with no policies.
        let (_tmp, pool, mut actor, _rx, _blocked) = crate::blocking::test_support::setup().await;
        actor.handle_event(focus("example.com")).await;

        // When 90s pass and focus switches, Then closed usage is persisted.
        actor.clock.advance(Duration::seconds(90));
        actor.handle_event(focus("other.com")).await;

        assert_eq!(closed_domain_millis(&pool, "example.com").await, 90_000);
    }

    #[tokio::test]
    async fn domain_tick_re_evaluation_expires_time_limit() {
        // Given a 1-minute TimeLimit policy for example.com.
        let (_tmp, _pool, mut actor, mut rx, blocked_domains) =
            crate::blocking::test_support::setup().await;
        create_domain_policy(&actor, "example.com", Effect::TimeLimit, 100, 1).await;
        actor.handle_event(focus("example.com")).await;
        assert!(
            blocked_domains
                .read()
                .await
                .get(&Uid(1000))
                .is_none_or(|per_user| per_user.is_empty())
        );

        // When the clock passes the limit and the minute tick fires, Then
        // the domain becomes blocked with DomainTimeLimit.
        actor.clock.advance(Duration::seconds(120));
        actor
            .handle_internal_event(InternalEvent::Flush(None), "test tick")
            .await;

        let blocks = blocked_domains.read().await;
        let entry = blocks
            .get(&Uid(1000))
            .and_then(|per_user| per_user.get(&DomainPattern::new("example.com").unwrap()))
            .expect("time-limit entry after tick");
        assert_eq!(entry.reason, BlockReason::DomainTimeLimit);
        drop(blocks);
        assert!(domain_signals(&mut rx).iter().any(|s| s.2));
    }

    #[tokio::test]
    async fn domain_unfocus_flushes_usage_and_unblocks() {
        // Given a blocked focused domain.
        let (_tmp, pool, mut actor, mut rx, blocked_domains) =
            crate::blocking::test_support::setup().await;
        create_domain_policy(&actor, "example.com", Effect::Block, 100, 0).await;
        actor.handle_event(focus("www.example.com")).await;
        domain_signals(&mut rx);

        // When 30s pass and the domain unfocuses, Then usage is flushed,
        // the entry is removed, and blocked:false is emitted.
        actor.clock.advance(Duration::seconds(30));
        actor
            .handle_event(PlatformEvent::DomainUnfocus { uid: Uid(1000) })
            .await;

        let blocks = blocked_domains.read().await;
        assert!(
            blocks
                .get(&Uid(1000))
                .is_none_or(|per_user| per_user.is_empty())
        );
        drop(blocks);
        assert_eq!(closed_domain_millis(&pool, "www.example.com").await, 30_000);
        let signals = domain_signals(&mut rx);
        assert_eq!(signals.len(), 1);
        assert!(!signals[0].2);
    }

    fn app_input(app: &str, effect: Effect, priority: i64, limit: i64) -> PolicyInput {
        PolicyInput {
            name: format!("policy-{app}"),
            effect,
            target_type: TargetType::App,
            app_class: AppClass::new(app).unwrap(),
            category_name: String::new(),
            domain_pattern: DomainPattern::new("unknown").unwrap(),
            priority,
            time_limit_minutes: limit,
            schedule_json: "[]".into(),
        }
    }

    async fn create_app_policy(
        actor: &TestActor,
        app: &str,
        effect: Effect,
        priority: i64,
        limit: i64,
    ) -> i64 {
        actor
            .policy_repo
            .create(
                app_input(app, effect, priority, limit),
                Uid(1000),
                Uid(1000),
            )
            .await
            .expect("create app policy")
    }

    fn app_focus_event(app: &str, uid: Uid) -> PlatformEvent {
        PlatformEvent::Focus {
            app_class: AppClass::new(app).unwrap(),
            title: wellbeing_core::WindowTitle::new("test"),
            uid,
        }
    }

    fn drain_signals(rx: &mut tokio::sync::mpsc::Receiver<DaemonSignal>) -> Vec<DaemonSignal> {
        let mut out = Vec::new();
        while let Ok(signal) = rx.try_recv() {
            out.push(signal);
        }
        out
    }

    fn app_blocked_transitions(signals: &[DaemonSignal]) -> Vec<(Uid, bool)> {
        signals
            .iter()
            .filter_map(|s| match s {
                DaemonSignal::AppBlocked { uid, blocked, .. } => Some((*uid, *blocked)),
                _ => None,
            })
            .collect()
    }

    /// Given a Block policy resolved into the cache, when the policy
    /// row is deleted directly in the DB (bypassing `PolicyChanged`),
    /// then evaluation still hits the cache; when `PolicyChanged`
    /// arrives, caches invalidate and the next evaluation unblocks.
    /// A policy owned by uid 1000 never blocks uid 1001.
    #[tokio::test]
    async fn policy_cache_serves_until_policy_changed_invalidation() {
        let (_tmp, pool, mut actor, mut rx, _blocked) =
            crate::blocking::test_support::setup().await;
        let policy_id = create_app_policy(&actor, "firefox", Effect::Block, 100, 0).await;

        // When firefox is focused for uid 1000, then it blocks; the
        // same focus for uid 1001 is unrestricted (per-uid isolation).
        actor
            .handle_event(app_focus_event("firefox", Uid(1000)))
            .await;
        actor
            .handle_event(app_focus_event("firefox", Uid(1001)))
            .await;
        assert_eq!(
            app_blocked_transitions(&drain_signals(&mut rx)),
            vec![(Uid(1000), true)]
        );

        // When the row is deleted behind the cache's back and focus is
        // re-evaluated, then the cached verdict still applies (no
        // unblock transition).
        let conn = pool.client().await.expect("client");
        conn.execute("DELETE FROM policies WHERE id = ?1", (policy_id as i32,))
            .await
            .expect("raw delete");
        drop(conn);
        actor
            .handle_event(app_focus_event("firefox", Uid(1000)))
            .await;
        assert!(app_blocked_transitions(&drain_signals(&mut rx)).is_empty());

        // When PolicyChanged is delivered, then caches invalidate and
        // the next evaluation reads the (now empty) policy set.
        actor
            .handle_internal_event(
                InternalEvent::PolicyChanged {
                    owner_id: Uid(1000),
                },
                "test mutation",
            )
            .await;
        actor
            .handle_event(app_focus_event("firefox", Uid(1000)))
            .await;
        assert_eq!(
            app_blocked_transitions(&drain_signals(&mut rx)),
            vec![(Uid(1000), false)]
        );
    }

    async fn seed_app_usage(actor: &TestActor, pool: &DbPool, app: &str, dates: &[&str]) {
        let app_class = AppClass::new(app).unwrap();
        let app_id = actor
            .blocking_repo
            .ensure_app(&app_class)
            .await
            .expect("ensure app");
        let conn = pool.client().await.expect("client");
        for date in dates {
            conn.execute(
                "INSERT INTO daily_usage_by_app (date, user_id, app_id, closed_millis, \
                 open_millis) VALUES (?1, 1000, ?2, 120000, 0)",
                (*date, app_id),
            )
            .await
            .expect("seed usage");
        }
    }

    /// Given a Notify policy over threshold, when evaluation repeats on
    /// the same clock day, then only one desktop notification fires;
    /// after the clock crosses a day, it fires again.
    #[tokio::test]
    async fn notify_fires_once_per_day_per_policy() {
        let (_tmp, pool, mut actor, _rx, _blocked) = crate::blocking::test_support::setup().await;
        create_app_policy(&actor, "firefox", Effect::Notify, 100, 1).await;
        // VirtualClock starts at 1970-01-12 (dt(1_000_000) seconds);
        // +25h lands on 1970-01-13. Seed both days above the limit.
        seed_app_usage(&actor, &pool, "firefox", &["1970-01-12", "1970-01-13"]).await;

        actor
            .handle_event(app_focus_event("firefox", Uid(1000)))
            .await;
        actor
            .handle_event(app_focus_event("firefox", Uid(1000)))
            .await;
        assert_eq!(actor.platform.notify_calls(), 1);

        actor.clock.advance(Duration::hours(25));
        actor
            .handle_event(app_focus_event("firefox", Uid(1000)))
            .await;
        assert_eq!(actor.platform.notify_calls(), 2);
    }

    /// Given a tracked Focus and no registered plugin, when the
    /// per-uid minute-tick evaluation runs, then the tracked app is
    /// evaluated and UsageUpdated is emitted without any plugin
    /// round-trip. (The tick fan-out itself iterates registered uids;
    /// this exercises the per-uid tracked branch directly.)
    #[tokio::test]
    async fn minute_tick_uses_tracked_focus_without_plugin() {
        let (_tmp, _pool, mut actor, mut rx, _blocked) =
            crate::blocking::test_support::setup().await;
        create_app_policy(&actor, "firefox", Effect::Block, 100, 0).await;
        actor
            .handle_event(app_focus_event("firefox", Uid(1000)))
            .await;
        drain_signals(&mut rx);

        let now = actor.clock.now();
        actor
            .evaluate_single_uid(Uid(1000), now)
            .await
            .expect("tracked tick evaluation");

        let signals = drain_signals(&mut rx);
        assert!(
            signals
                .iter()
                .any(|s| matches!(s, DaemonSignal::UsageUpdated { uid: Uid(1000) })),
            "tracked tick must emit UsageUpdated: {signals:?}"
        );
    }

    /// Given a Focus cleared by Unfocus, when the minute tick fires,
    /// then tracked focus is gone and the (/pluginless) fallback emits
    /// no UsageUpdated.
    #[tokio::test]
    async fn unfocus_clears_tracked_focus_for_tick() {
        let (_tmp, _pool, mut actor, mut rx, _blocked) =
            crate::blocking::test_support::setup().await;
        actor
            .handle_event(app_focus_event("firefox", Uid(1000)))
            .await;
        actor
            .handle_event(PlatformEvent::Unfocus { uid: Uid(1000) })
            .await;
        drain_signals(&mut rx);

        actor
            .handle_internal_event(InternalEvent::Flush(None), "test tick")
            .await;

        assert!(drain_signals(&mut rx).is_empty());
    }

    /// Given tracked focus confirmed longer ago than the revalidation
    /// window, when the per-uid tick evaluation runs, then it falls
    /// back to the plugin probe (absent here: no plugin registered, so
    /// no UsageUpdated) instead of trusting the stale entry.
    #[tokio::test]
    async fn stale_tracked_focus_falls_back_to_plugin_probe() {
        let (_tmp, _pool, mut actor, mut rx, _blocked) =
            crate::blocking::test_support::setup().await;
        actor
            .handle_event(app_focus_event("firefox", Uid(1000)))
            .await;
        drain_signals(&mut rx);

        // Within the window the tracked entry still serves.
        let now = actor.clock.now();
        actor
            .evaluate_single_uid(Uid(1000), now)
            .await
            .expect("fresh tracked evaluation");
        assert!(
            drain_signals(&mut rx)
                .iter()
                .any(|s| matches!(s, DaemonSignal::UsageUpdated { uid: Uid(1000) }))
        );

        // Past the window (10 minutes), the entry is re-probed.
        actor.clock.advance(Duration::minutes(10));
        let now = actor.clock.now();
        actor
            .evaluate_single_uid(Uid(1000), now)
            .await
            .expect("stale tracked evaluation");
        assert!(drain_signals(&mut rx).is_empty());
    }

    /// Given tracked focus, when a plugin (re-)registration for the
    /// uid is delivered, then tracked focus is cleared and the next
    /// tick evaluation falls back to the plugin probe.
    #[tokio::test]
    async fn plugin_registered_clears_tracked_focus() {
        let (_tmp, _pool, mut actor, mut rx, _blocked) =
            crate::blocking::test_support::setup().await;
        actor
            .handle_event(app_focus_event("firefox", Uid(1000)))
            .await;
        drain_signals(&mut rx);

        actor
            .handle_internal_event(
                InternalEvent::PluginRegistered { uid: Uid(1000) },
                "test registration",
            )
            .await;
        let now = actor.clock.now();
        actor
            .evaluate_single_uid(Uid(1000), now)
            .await
            .expect("post-registration evaluation");

        assert!(drain_signals(&mut rx).is_empty());
    }

    /// Given a category-policy input, build it for a category name.
    fn category_input(category: &str, effect: Effect, priority: i64) -> PolicyInput {
        PolicyInput {
            name: format!("policy-cat-{category}"),
            effect,
            target_type: TargetType::Category,
            app_class: AppClass::new("unknown").unwrap(),
            category_name: category.to_string(),
            domain_pattern: DomainPattern::new("unknown").unwrap(),
            priority,
            time_limit_minutes: 0,
            schedule_json: "[]".into(),
        }
    }

    /// Given a Category Block policy matching firefox's category,
    /// when category resolution fails transiently (table renamed
    /// away) and then recovers, then the failed evaluation does not
    /// poison the policy cache: the next evaluation blocks. (Regression
    /// test: the cache key omits categories, so an error-path empty
    /// category list must never be cached.)
    #[tokio::test]
    async fn category_fetch_error_does_not_poison_policy_cache() {
        let (_tmp, pool, mut actor, mut rx, _blocked) =
            crate::blocking::test_support::setup().await;
        let app = AppClass::new("firefox").unwrap();
        let app_id = actor
            .blocking_repo
            .ensure_app(&app)
            .await
            .expect("ensure app");
        actor
            .policy_repo
            .create(
                category_input("Entertainment", Effect::Block, 100),
                Uid(1000),
                Uid(1000),
            )
            .await
            .expect("create category policy");
        {
            // Direct insert: CategoryDao::upsert_app_category is
            // currently broken against the schema (its updated_at
            // column does not exist) — pre-existing, flagged in the
            // builder report, not fixed here.
            let conn = pool.client().await.expect("client");
            conn.execute(
                "INSERT INTO app_categories (app_id, user_id, category, display_name) \
                 VALUES (?1, 1000, 2, NULL)",
                (app_id,),
            )
            .await
            .expect("assign category");
            conn.execute(
                "ALTER TABLE app_categories RENAME TO app_categories_bak",
                (),
            )
            .await
            .expect("rename away");
        }

        // When focus is evaluated during the outage, Then the category
        // policy cannot resolve and nothing blocks (previous behavior:
        // warn + empty categories).
        actor
            .handle_event(app_focus_event("firefox", Uid(1000)))
            .await;
        assert!(app_blocked_transitions(&drain_signals(&mut rx)).is_empty());

        // When the table is restored and focus re-evaluates in the
        // same minute, Then the category policy resolves and blocks —
        // proving the error-path resolution was not cached.
        {
            let conn = pool.client().await.expect("client");
            conn.execute(
                "ALTER TABLE app_categories_bak RENAME TO app_categories",
                (),
            )
            .await
            .expect("rename back");
        }
        actor
            .handle_event(app_focus_event("firefox", Uid(1000)))
            .await;
        assert_eq!(
            app_blocked_transitions(&drain_signals(&mut rx)),
            vec![(Uid(1000), true)]
        );
    }
}
