//! Event handlers for [`EnforcerActor`].
//!
//! Every [`PlatformEvent`] is buffered as-is, except exact repeats of
//! the tracked Focus/Block (same app, title, and kind per uid), which
//! are dropped entirely. A same-app title change (kind unchanged) is
//! buffered with the tracked title updated, but skips evaluation —
//! the minute tick and policy-mutation re-evaluation still apply
//! fresh verdicts. Focus/Block payloads update the enforcer's
//! tracked last-known focus per uid (cleared by
//! Unfocus/Idle/LogOut/Locked/Power events).
//!
//! App-level Idle/LogOut/Locked/Power events also stop domain accrual
//! for the uid (the tracked domain is flushed and forgotten, blocked
//! entries kept); app Unfocus and Resume do not — after Resume domain
//! accrual restarts only on the next DomainFocus signal or bridge
//! registration resync.
//!
//! On every `Focus`/`Block` event, the event's own payload is used directly
//! for evaluation instead of re-querying the plugin's `GetFocusState` D-Bus
//! method. This avoids a timing race where the compositor could switch
//! focus between signal receipt and method call. The periodic minute-ticker
//! (`evaluate_and_enforce`) evaluates the tracked focus when known and
//! skips silently otherwise — tracked state is seeded by the registration
//! resync and maintained by signals, never by tick-time client queries.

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

        let mut should_evaluate = matches!(
            event,
            PlatformEvent::Focus { .. } | PlatformEvent::Block { .. }
        );

        let uid = event.uid();
        // Tracked-focus lifecycle: Focus/Block set it; close-class
        // events clear it. Resume and domain events leave it intact.
        match &event {
            PlatformEvent::Focus {
                app_class,
                title,
                uid,
            }
            | PlatformEvent::Block {
                app_class,
                title,
                uid,
            } => {
                let blocked = matches!(&event, PlatformEvent::Block { .. });
                if let Some(tracked) = self.tracked_focus(*uid).await {
                    let same_app = tracked.app_class == *app_class;
                    if same_app && tracked.title == *title && tracked.blocked == blocked {
                        // Exact repeat of the tracked Focus/Block:
                        // drop it — no evaluation, no buffer push.
                        // Policy mutations re-evaluate via their own
                        // path and the minute tick catches limit
                        // crossings.
                        return;
                    }
                    if same_app && tracked.blocked == blocked {
                        // Same app and kind, new title: fall through
                        // to buffering (timeline continuity) with
                        // evaluation skipped.
                        should_evaluate = false;
                    }
                }
                self.remember_focus(*uid, app_class, title, blocked).await;
            }
            PlatformEvent::Unfocus { uid } => {
                self.forget_focus(*uid).await;
            }
            // Idle/lock-class events also stop domain accrual: the
            // tracked domain is flushed and forgotten (blocked
            // entries kept). App Unfocus above does not — a shown
            // desktop is not a browser unfocus.
            PlatformEvent::Idle { uid }
            | PlatformEvent::LogOut { uid }
            | PlatformEvent::Locked { uid }
            | PlatformEvent::PowerEvent { uid, .. } => {
                self.forget_focus(*uid).await;
                self.stop_domain_accrual(*uid).await;
            }
            // Resume keeps the tracked focus (the pre-idle app is
            // still focused after unlock) and does not itself restart
            // domain accrual; accrual restarts on the next
            // DomainFocus signal or registration resync.
            // Domain events return earlier and never reach this match.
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
        // Same-domain repeat: keep the original start (no flush DB
        // write, no restart of accrual); evaluation below still runs.
        let same_domain = self
            .current_domains
            .get(&uid)
            .is_some_and(|current| current.domain == domain);
        if !same_domain {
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
        }
        if let Err(e) = self.apply_domain_evaluation(uid, &domain, now).await {
            warn!(error = %e, ?uid, %domain, "domain focus evaluation failed");
        }
    }

    /// Stop domain accrual for `uid`: flush the tracked domain's
    /// elapsed usage (entry removal is inside `flush_current_domain`)
    /// without touching blocked-domain entries. Used by bridge
    /// (re-)registration and app-level Idle/LogOut/Locked/Power.
    pub(super) async fn stop_domain_accrual(&mut self, uid: Uid) {
        if let Err(e) = self.flush_current_domain(uid, self.clock.now()).await {
            error!(error = %e, ?uid, "stop_domain_accrual: failed to flush domain usage");
        }
    }

    /// Bridge unfocus: flush elapsed usage, clear tracking, and remove
    /// any blocked entry for the previously focused domain.
    pub(super) async fn handle_domain_unfocus(&mut self, uid: Uid) {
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
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use chrono::Duration;
    use tokio::sync::RwLock;
    use wellbeing_core::{
        AppClass, BlockReason, Category, Clock, DomainPattern, Effect, PluginInstanceId,
        PolicyInput, TargetType, Uid,
        dbus_constants::{
            BRIDGE_INTERFACE, BRIDGE_OBJECT_PATH, DAEMON_BUS_NAME, DAEMON_OBJECT_PATH,
            DOMAIN_EVENT_SIGNAL, PLUGIN_INTERFACE, PLUGIN_OBJECT_PATH,
        },
    };

    use super::super::InternalEvent;
    use crate::blocking::test_support::MockPlatform;
    use crate::platform::PlatformEvent;
    use crate::signal::DaemonSignal;
    use crate::store::DbPool;
    use crate::store::daos::categories::CategoryDao;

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
        closed_domain_millis_for(pool, Uid(1000), domain).await
    }

    async fn closed_domain_millis_for(pool: &DbPool, uid: Uid, domain: &str) -> i64 {
        let conn = pool.client().await.expect("client");
        let mut result = conn
            .query(
                "SELECT closed_millis FROM daily_usage_by_domain \
                 WHERE user_id = ?1 AND domain = ?2",
                (i64::from(uid.0), domain),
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

    /// Given a Focus event already tracked for the uid, when the exact
    /// same Focus (app, title, kind) arrives again, then it is dropped
    /// entirely: not buffered a second time.
    #[tokio::test]
    async fn identical_focus_repeat_is_dropped_not_buffered() {
        let (_tmp, _pool, mut actor, _rx, _blocked) = crate::blocking::test_support::setup().await;
        let event = PlatformEvent::Focus {
            app_class: AppClass::new("firefox").unwrap(),
            title: wellbeing_core::WindowTitle::new("test"),
            uid: Uid(1000),
        };

        actor.handle_event(event.clone()).await;
        actor.handle_event(event).await;

        assert_eq!(actor.event_buffer.len(), 1);
    }

    /// Given a tracked Focus for an app, when the same app is focused
    /// again with a different title (kind unchanged), then the event
    /// is buffered for timeline continuity but evaluation is skipped:
    /// a Block policy created since and cache-invalidated via
    /// `PolicyChanged` (whose own re-evaluation path has no plugin
    /// to query here, leaving tracked focus intact) is NOT applied
    /// by the title-change event — no AppBlocked transition and no
    /// blocked-map entry. The minute tick still re-evaluates the
    /// tracked focus and blocks.
    #[tokio::test]
    async fn same_app_title_change_buffers_but_skips_evaluation() {
        let (_tmp, _pool, mut actor, mut rx, _blocked) =
            crate::blocking::test_support::setup().await;
        let focus_with_title = |title: &str| PlatformEvent::Focus {
            app_class: AppClass::new("firefox").unwrap(),
            title: wellbeing_core::WindowTitle::new(title),
            uid: Uid(1000),
        };

        // Given a tracked Focus with no policies in place.
        actor.handle_event(focus_with_title("first title")).await;
        assert!(app_blocked_transitions(&drain_signals(&mut rx)).is_empty());

        // When a Block policy appears and caches are invalidated via
        // PolicyChanged, then a same-app Focus with a new title is
        // buffered but not evaluated (a fresh evaluation would now
        // find the policy and block).
        create_app_policy(&actor, "firefox", Effect::Block, 100, 0).await;
        actor
            .handle_internal_event(
                InternalEvent::PolicyChanged {
                    owner_id: Uid(1000),
                },
                "test mutation",
            )
            .await;
        actor.handle_event(focus_with_title("second title")).await;

        assert_eq!(actor.event_buffer.len(), 2);
        assert!(
            app_blocked_transitions(&drain_signals(&mut rx)).is_empty(),
            "title-change Focus must skip evaluation"
        );
        let blocked_apps = actor.blocked_apps.read().await;
        assert!(
            blocked_apps
                .get(&Uid(1000))
                .is_none_or(|per_user| per_user.is_empty()),
            "title-change Focus must not populate blocked_apps"
        );
        drop(blocked_apps);

        // When the minute tick evaluates the tracked focus, then the
        // Block policy applies.
        let now = actor.clock.now();
        actor
            .evaluate_single_uid(Uid(1000), now)
            .await
            .expect("tick evaluation");
        assert_eq!(
            app_blocked_transitions(&drain_signals(&mut rx)),
            vec![(Uid(1000), true)]
        );
    }

    /// Given a tracked domain under a 1-minute TimeLimit policy and
    /// not yet over the limit, when the same domain is focused again
    /// after the clock advances past the limit, then no flush/restart
    /// happens (start unchanged, nothing credited to closed usage)
    /// but domain evaluation still runs: open elapsed pushes usage
    /// over the limit, producing a blocked entry and signal.
    #[tokio::test]
    async fn same_domain_repeat_skips_flush_but_still_evaluates() {
        let (_tmp, pool, mut actor, mut rx, blocked_domains) =
            crate::blocking::test_support::setup().await;
        create_domain_policy(&actor, "example.com", Effect::TimeLimit, 100, 1).await;
        actor.handle_event(focus("example.com")).await;
        let start_millis = actor.current_domains[&Uid(1000)].start_millis;
        assert!(domain_signals(&mut rx).is_empty());

        actor.clock.advance(Duration::seconds(90));
        actor.handle_event(focus("example.com")).await;

        assert_eq!(actor.current_domains[&Uid(1000)].start_millis, start_millis);
        assert_eq!(closed_domain_millis(&pool, "example.com").await, 0);
        let blocks = blocked_domains.read().await;
        let entry = blocks
            .get(&Uid(1000))
            .and_then(|per_user| per_user.get(&DomainPattern::new("example.com").unwrap()))
            .expect("blocked entry after same-domain repeat");
        assert_eq!(entry.reason, BlockReason::DomainTimeLimit);
        drop(blocks);
        let signals = domain_signals(&mut rx);
        assert_eq!(signals.len(), 1);
        assert!(signals[0].2);
        assert_eq!(signals[0].3, BlockReason::DomainTimeLimit);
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

    /// Given a registered bridge and a tracked domain, when 4
    /// minutes pass and then 4 Flush ticks fire at the production
    /// 60s cadence (tracked age reaching 8min), then each tick
    /// evaluates the tracked domain without any probe — the tick
    /// trusts tracked state while the bridge is registered, at any
    /// age — and accrual stays continuous.
    #[tokio::test]
    async fn tracked_domain_evaluates_at_any_age_while_bridge_registered() {
        use crate::blocking::test_support::setup_with_bridge_registry;
        let bridge_registry = Arc::new(RwLock::new(crate::dbus::BridgeRegistry::new()));
        let instance_id = PluginInstanceId::new("bridge-tracked-domain-age");
        if !register_proxy_bridge(&bridge_registry, Uid(1000), instance_id).await {
            eprintln!(
                "skipping tracked_domain_evaluates_at_any_age_while_bridge_registered: dbus-daemon not available"
            );
            return;
        }
        let (_tmp, pool, mut actor, _rx, _blocked) =
            setup_with_bridge_registry(bridge_registry.clone()).await;

        actor.handle_event(focus("example.com")).await;

        // When 4 minutes pass and then 4 more minutes pass at the
        // production tick cadence, then each tick evaluates the
        // tracked domain (tracked age reaching 8min) with no probe
        // against the unreachable proxy bridge: the domain stays
        // tracked and the tick flushes close 8 minutes in 60s
        // credits.
        actor.clock.advance(Duration::minutes(4));
        for _ in 0..4 {
            actor.clock.advance(Duration::seconds(60));
            actor
                .handle_internal_event(InternalEvent::Flush(None), "test tick")
                .await;
        }
        assert!(
            bridge_registry.read().await.contains_uid(&Uid(1000)),
            "tracked domain with registered bridge must not be probed/unregistered"
        );
        assert!(actor.current_domains.contains_key(&Uid(1000)));
        assert_eq!(closed_domain_millis(&pool, "example.com").await, 480_000);

        // When 1 more minute passes and focus ends, then total closed
        // usage is a continuous 9 minutes: no double-count, no gap.
        actor.clock.advance(Duration::minutes(1));
        actor
            .handle_event(PlatformEvent::DomainUnfocus { uid: Uid(1000) })
            .await;
        assert_eq!(closed_domain_millis(&pool, "example.com").await, 540_000);
        assert!(actor.current_domains.is_empty());
    }

    /// Given a registered bridge but no tracked domain, when the
    /// Flush tick fires, then the tick is a silent no-op for the uid:
    /// no probe (state-query), no unregister, no seed, no emit.
    /// Seeding is the bridge's registration resync, not the tick.
    #[tokio::test]
    async fn tick_untracked_registered_bridge_is_silent_noop() {
        use crate::blocking::test_support::setup_with_bridge_registry;
        let bridge_registry = Arc::new(RwLock::new(crate::dbus::BridgeRegistry::new()));
        let instance_id = PluginInstanceId::new("bridge-untracked-noop");
        if !register_proxy_bridge(&bridge_registry, Uid(1000), instance_id.clone()).await {
            eprintln!(
                "skipping tick_untracked_registered_bridge_is_silent_noop: dbus-daemon not available"
            );
            return;
        }
        let (_tmp, _pool, mut actor, mut rx, _blocked) =
            setup_with_bridge_registry(bridge_registry.clone()).await;

        // When 6 minutes pass and the Flush tick fires, then no
        // probe is attempted against the unreachable proxy bridge:
        // registration survives, nothing is seeded or emitted.
        actor.clock.advance(Duration::minutes(6));
        actor
            .handle_internal_event(InternalEvent::Flush(None), "test tick")
            .await;
        assert!(
            bridge_registry.read().await.contains_uid(&Uid(1000)),
            "untracked registered bridge tick must not probe/unregister"
        );
        assert!(actor.current_domains.is_empty());
        let signals = drain_signals(&mut rx);
        assert!(
            !signals
                .iter()
                .any(|s| matches!(s, DaemonSignal::UsageUpdated { .. })),
            "untracked tick must skip silently: {signals:?}"
        );
    }

    #[tokio::test]
    async fn domain_tick_re_evaluation_expires_time_limit() {
        use crate::blocking::test_support::setup_with_bridge_registry;
        // Given a 1-minute TimeLimit policy for example.com and a
        // registered bridge (tracked domains are evaluated by the
        // tick only while their bridge is registered).
        let bridge_registry = Arc::new(RwLock::new(crate::dbus::BridgeRegistry::new()));
        let instance_id = PluginInstanceId::new("bridge-time-limit-tick");
        if !register_proxy_bridge(&bridge_registry, Uid(1000), instance_id).await {
            eprintln!(
                "skipping domain_tick_re_evaluation_expires_time_limit: dbus-daemon not available"
            );
            return;
        }
        let (_tmp, _pool, mut actor, mut rx, blocked_domains) =
            setup_with_bridge_registry(bridge_registry).await;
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

    /// Re-focus `event`'s app for a fresh evaluation: an identical
    /// repeat Focus is coalesced (dropped), so clear tracked focus
    /// with Unfocus first, then deliver the Focus again.
    async fn refocus_after_unfocus(actor: &mut TestActor, event: PlatformEvent) {
        actor
            .handle_event(PlatformEvent::Unfocus { uid: event.uid() })
            .await;
        actor.handle_event(event).await;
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
        refocus_after_unfocus(&mut actor, app_focus_event("firefox", Uid(1000))).await;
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
        refocus_after_unfocus(&mut actor, app_focus_event("firefox", Uid(1000))).await;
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

    /// Given a Notify app policy over threshold and no registered
    /// plugin, when the app is evaluated, then the notification is
    /// dropped WITHOUT recording the daily throttle: registering a
    /// fake plugin afterwards lets the same-day re-evaluation deliver
    /// exactly once, and the next day delivers again.
    #[tokio::test]
    async fn app_notify_routes_to_registered_plugin_and_records_throttle_on_delivery() {
        use crate::blocking::test_support::{plugin_proxy_at, setup, spawn_private_bus};
        use crate::platform::Platform;

        let Some(bus) = spawn_private_bus() else {
            eprintln!(
                "skipping app_notify_routes_to_registered_plugin_and_records_throttle_on_delivery: dbus-daemon not available"
            );
            return;
        };
        let recorder: NotifyRecorder = Arc::new(std::sync::Mutex::new(Vec::new()));
        let _plugin_server = serve_fake_plugin(
            bus.address(),
            recorder.clone(),
            Arc::new(AtomicBool::new(false)),
        )
        .await;
        let Some(proxy) = plugin_proxy_at(bus.address()).await else {
            eprintln!(
                "skipping app_notify_routes_to_registered_plugin_and_records_throttle_on_delivery: cannot build plugin proxy"
            );
            return;
        };
        let (_tmp, pool, mut actor, _rx, _blocked) = setup().await;
        create_app_policy(&actor, "firefox", Effect::Notify, 100, 1).await;
        seed_app_usage(&actor, &pool, "firefox", &["1970-01-12", "1970-01-13"]).await;

        // No plugin registered for the uid: drop, no throttle record.
        actor
            .handle_event(app_focus_event("firefox", Uid(1000)))
            .await;
        assert!(recorder.lock().expect("notify recorder").is_empty());

        // Registering the fake plugin lets the same-day re-evaluation
        // deliver (proving the drop above recorded nothing).
        actor.platform.registry().write().await.register(
            PluginInstanceId::new("fake-plugin"),
            Uid(1000),
            proxy,
        );
        refocus_after_unfocus(&mut actor, app_focus_event("firefox", Uid(1000))).await;
        assert_eq!(
            recorder.lock().expect("notify recorder").clone(),
            vec![(
                "Usage limit reached".to_string(),
                "firefox has exceeded its usage threshold.".to_string(),
            )]
        );

        // Delivery recorded the throttle: same-day re-evaluation is due no more.
        refocus_after_unfocus(&mut actor, app_focus_event("firefox", Uid(1000))).await;
        assert_eq!(recorder.lock().expect("notify recorder").len(), 1);

        // Next clock day: due again.
        actor.clock.advance(Duration::hours(25));
        refocus_after_unfocus(&mut actor, app_focus_event("firefox", Uid(1000))).await;
        assert_eq!(recorder.lock().expect("notify recorder").len(), 2);
    }

    /// Given a Notify domain policy over threshold and no registered
    /// bridge, when the domain is evaluated, then the notification is
    /// dropped WITHOUT recording the daily throttle: registering a
    /// fake bridge (through the real `RegisterBridge`) afterwards
    /// lets the same-day re-evaluation deliver exactly once.
    #[tokio::test]
    async fn domain_notify_routes_to_registered_bridge_and_records_throttle_on_delivery() {
        use crate::blocking::test_support::{setup_with_bridge_registry, spawn_private_bus};

        let Some(bus) = spawn_private_bus() else {
            eprintln!(
                "skipping domain_notify_routes_to_registered_bridge_and_records_throttle_on_delivery: dbus-daemon not available"
            );
            return;
        };
        let bridge_registry = Arc::new(RwLock::new(crate::dbus::BridgeRegistry::new()));
        let (_tmp, pool, mut actor, _rx, blocked_domains) =
            setup_with_bridge_registry(bridge_registry.clone()).await;
        let uid = live_test_uid();
        actor
            .policy_repo
            .create(
                domain_input("example.com", Effect::Notify, 100, 1),
                uid,
                uid,
            )
            .await
            .expect("create domain Notify policy");
        let focus_event = PlatformEvent::DomainFocus {
            uid,
            domain: DomainPattern::new("example.com").unwrap(),
        };
        actor.handle_event(focus_event.clone()).await;
        actor.clock.advance(Duration::seconds(61));

        // Over threshold with no bridge registered: drop, no record.
        actor.handle_event(focus_event.clone()).await;

        let recorder: NotifyRecorder = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = serve_fake_bridge(
            bus.address(),
            "example.com",
            recorder.clone(),
            Arc::new(AtomicBool::new(false)),
        )
        .await;
        let (_daemon_conn, _events, _signals) =
            serve_daemon_interface(bus.address(), &actor, &pool, blocked_domains).await;
        register_fake_bridge(&server).await;
        assert!(bridge_registry.read().await.contains_uid(&uid));

        // Same-day re-evaluation now delivers through the bridge.
        actor.handle_event(focus_event.clone()).await;
        assert_eq!(
            recorder.lock().expect("notify recorder").clone(),
            vec![(
                "Usage limit reached".to_string(),
                "example.com has exceeded its usage threshold.".to_string(),
            )]
        );

        // Delivery recorded the throttle: no second same-day delivery.
        actor.handle_event(focus_event).await;
        assert_eq!(recorder.lock().expect("notify recorder").len(), 1);
    }

    /// Given registered fake plugin and bridge whose `NotifyUser`
    /// both reply with a D-Bus error, when Notify policies are over
    /// threshold, then each attempt is recorded by the fake but the
    /// daemon records NO daily throttle: the next evaluation
    /// re-attempts delivery on both sides (attempt counts climb),
    /// focus/domain tracking and block state are otherwise
    /// unaffected, and once the fakes stop erroring a delivery
    /// succeeds and only then is the throttle recorded.
    #[tokio::test]
    async fn notify_user_error_replies_retry_without_recording_throttle() {
        use crate::blocking::test_support::{
            plugin_proxy_at, setup_with_bridge_registry, spawn_private_bus,
        };
        use crate::platform::Platform;

        let Some(bus) = spawn_private_bus() else {
            eprintln!(
                "skipping notify_user_error_replies_retry_without_recording_throttle: dbus-daemon not available"
            );
            return;
        };
        let plugin_recorder: NotifyRecorder = Arc::new(std::sync::Mutex::new(Vec::new()));
        let plugin_fail = Arc::new(AtomicBool::new(true));
        let _plugin_server =
            serve_fake_plugin(bus.address(), plugin_recorder.clone(), plugin_fail.clone()).await;
        let Some(plugin_proxy) = plugin_proxy_at(bus.address()).await else {
            eprintln!(
                "skipping notify_user_error_replies_retry_without_recording_throttle: cannot build plugin proxy"
            );
            return;
        };
        let bridge_recorder: NotifyRecorder = Arc::new(std::sync::Mutex::new(Vec::new()));
        let bridge_fail = Arc::new(AtomicBool::new(true));
        let bridge_registry = Arc::new(RwLock::new(crate::dbus::BridgeRegistry::new()));
        let (_tmp, pool, mut actor, _rx, blocked_domains) =
            setup_with_bridge_registry(bridge_registry.clone()).await;
        let bridge_server = serve_fake_bridge(
            bus.address(),
            "example.com",
            bridge_recorder.clone(),
            bridge_fail.clone(),
        )
        .await;
        let (_daemon_conn, _events, _signals) =
            serve_daemon_interface(bus.address(), &actor, &pool, blocked_domains).await;
        register_fake_bridge(&bridge_server).await;
        let live_uid = live_test_uid();
        assert!(bridge_registry.read().await.contains_uid(&live_uid));

        // App side: plugin registered but erroring.
        create_app_policy(&actor, "firefox", Effect::Notify, 100, 1).await;
        seed_app_usage(&actor, &pool, "firefox", &["1970-01-12"]).await;
        actor.platform.registry().write().await.register(
            PluginInstanceId::new("fake-plugin"),
            Uid(1000),
            plugin_proxy,
        );
        actor
            .handle_event(app_focus_event("firefox", Uid(1000)))
            .await;
        assert_eq!(plugin_recorder.lock().expect("notify recorder").len(), 1);
        // Error recorded no throttle: the re-evaluation re-attempts.
        refocus_after_unfocus(&mut actor, app_focus_event("firefox", Uid(1000))).await;
        assert_eq!(plugin_recorder.lock().expect("notify recorder").len(), 2);
        let blocked_apps = actor.blocked_apps.read().await;
        assert!(
            blocked_apps
                .get(&Uid(1000))
                .is_none_or(|per_user| per_user.is_empty()),
            "Notify error must not block the app"
        );
        drop(blocked_apps);
        // Errors stop: delivery succeeds, and only then is the
        // throttle recorded (same-day re-evaluation does not retry).
        plugin_fail.store(false, Ordering::SeqCst);
        refocus_after_unfocus(&mut actor, app_focus_event("firefox", Uid(1000))).await;
        assert_eq!(plugin_recorder.lock().expect("notify recorder").len(), 3);
        refocus_after_unfocus(&mut actor, app_focus_event("firefox", Uid(1000))).await;
        assert_eq!(plugin_recorder.lock().expect("notify recorder").len(), 3);

        // Domain side: bridge registered but erroring.
        actor
            .policy_repo
            .create(
                domain_input("example.com", Effect::Notify, 100, 1),
                live_uid,
                live_uid,
            )
            .await
            .expect("create domain Notify policy");
        let focus_event = PlatformEvent::DomainFocus {
            uid: live_uid,
            domain: DomainPattern::new("example.com").unwrap(),
        };
        actor.handle_event(focus_event.clone()).await;
        actor.clock.advance(Duration::seconds(61));
        actor.handle_event(focus_event.clone()).await;
        assert_eq!(bridge_recorder.lock().expect("notify recorder").len(), 1);
        // Error recorded no throttle: the re-evaluation re-attempts.
        actor.handle_event(focus_event.clone()).await;
        assert_eq!(bridge_recorder.lock().expect("notify recorder").len(), 2);
        assert!(
            actor.current_domains.contains_key(&live_uid),
            "Notify error must not disturb domain tracking"
        );
        let blocked_domains = actor.blocked_domains.read().await;
        assert!(
            blocked_domains
                .get(&live_uid)
                .is_none_or(|per_user| per_user.is_empty()),
            "Notify error must not block the domain"
        );
        drop(blocked_domains);
        bridge_fail.store(false, Ordering::SeqCst);
        actor.handle_event(focus_event.clone()).await;
        assert_eq!(
            bridge_recorder.lock().expect("notify recorder").clone(),
            vec![
                (
                    "Usage limit reached".to_string(),
                    "example.com has exceeded its usage threshold.".to_string(),
                );
                3
            ]
        );
        actor.handle_event(focus_event).await;
        assert_eq!(bridge_recorder.lock().expect("notify recorder").len(), 3);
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

    /// Given tracked domain focus and no registered plugin or bridge,
    /// when the clock advances a minute and the Flush tick fires, then
    /// elapsed is flushed to the DB and UsageUpdated is emitted for
    /// the uid (domain-only browsing must refresh the GUI; the app
    /// tick iterates plugin-registered uids only).
    #[tokio::test]
    async fn domain_only_tick_emits_usage_updated_and_flushes_elapsed() {
        let (_tmp, pool, mut actor, mut rx, _blocked) =
            crate::blocking::test_support::setup().await;
        actor.handle_event(focus("example.com")).await;
        drain_signals(&mut rx);

        actor.clock.advance(Duration::seconds(60));
        actor
            .handle_internal_event(InternalEvent::Flush(None), "test tick")
            .await;

        let signals = drain_signals(&mut rx);
        assert!(
            signals
                .iter()
                .any(|s| matches!(s, DaemonSignal::UsageUpdated { uid: Uid(1000) })),
            "domain-only tick must emit UsageUpdated: {signals:?}"
        );
        assert_eq!(closed_domain_millis(&pool, "example.com").await, 60_000);
    }

    /// Given a tracked domain, when 90s pass and `flush_buffer` runs,
    /// then the elapsed is credited to closed domain usage exactly
    /// once (inside the flush transaction) and the tracking start
    /// resets to the flush time; accrual then continues from there.
    #[tokio::test]
    async fn flush_buffer_credits_domain_elapsed_once_and_resets_start() {
        let (_tmp, pool, mut actor, _rx, _blocked) = crate::blocking::test_support::setup().await;
        actor.handle_event(focus("example.com")).await;

        actor.clock.advance(Duration::seconds(90));
        actor
            .flush_buffer()
            .await
            .expect("flush_buffer credits domains");

        assert_eq!(closed_domain_millis(&pool, "example.com").await, 90_000);
        assert_eq!(
            actor.current_domains[&Uid(1000)].start_millis,
            actor.clock.now().timestamp_millis(),
            "start_millis must reset to the flush time after commit"
        );

        actor.clock.advance(Duration::seconds(60));
        actor.flush_buffer().await.expect("second flush_buffer");
        assert_eq!(closed_domain_millis(&pool, "example.com").await, 150_000);
    }

    /// Given a tracked domain already credited by a flush, when a
    /// second flush runs immediately (no elapsed time between), then
    /// no additional domain millis are credited — the reset start
    /// prevents double-counting.
    #[tokio::test]
    async fn second_immediate_flush_credits_no_additional_domain_millis() {
        let (_tmp, pool, mut actor, _rx, _blocked) = crate::blocking::test_support::setup().await;
        actor.handle_event(focus("example.com")).await;

        actor.clock.advance(Duration::seconds(60));
        actor.flush_buffer().await.expect("first flush_buffer");
        assert_eq!(closed_domain_millis(&pool, "example.com").await, 60_000);

        actor
            .flush_buffer()
            .await
            .expect("second immediate flush_buffer");
        assert_eq!(closed_domain_millis(&pool, "example.com").await, 60_000);
    }

    /// Given no tracked domain and no registered bridge, when the
    /// Flush tick fires, then no UsageUpdated is emitted.
    #[tokio::test]
    async fn tick_without_tracked_domain_or_bridge_emits_no_usage_updated() {
        let (_tmp, _pool, mut actor, mut rx, _blocked) =
            crate::blocking::test_support::setup().await;

        actor
            .handle_internal_event(InternalEvent::Flush(None), "test tick")
            .await;

        let signals = drain_signals(&mut rx);
        assert!(
            !signals
                .iter()
                .any(|s| matches!(s, DaemonSignal::UsageUpdated { .. })),
            "tick with nothing tracked must not emit UsageUpdated: {signals:?}"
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

    /// Given tracked focus confirmed 10 minutes ago, when the
    /// per-uid tick evaluation runs,
    /// then the tracked entry is still evaluated and UsageUpdated
    /// is emitted: tracked state is trusted at any age, with no
    /// plugin probe (absent here: no plugin registered at all).
    #[tokio::test]
    async fn stale_tracked_focus_evaluates_without_probe() {
        let (_tmp, _pool, mut actor, mut rx, _blocked) =
            crate::blocking::test_support::setup().await;
        actor
            .handle_event(app_focus_event("firefox", Uid(1000)))
            .await;
        drain_signals(&mut rx);

        // The tracked entry serves immediately.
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

        // 10 minutes later the entry is old, but age no longer
        // gates trust: it still evaluates and emits, probe-free.
        actor.clock.advance(Duration::minutes(10));
        let now = actor.clock.now();
        actor
            .evaluate_single_uid(Uid(1000), now)
            .await
            .expect("stale tracked evaluation");
        assert!(
            drain_signals(&mut rx)
                .iter()
                .any(|s| matches!(s, DaemonSignal::UsageUpdated { uid: Uid(1000) })),
            "stale tracked focus must still evaluate and emit"
        );
    }

    /// Given a registered plugin but no tracked focus, when the
    /// Flush tick fires, then the tick is a silent no-op for the
    /// uid: no probe, no unregister, no emit. Seeding is the
    /// plugin's registration resync, not the tick.
    #[tokio::test]
    async fn tick_untracked_registered_plugin_is_silent_noop() {
        use crate::platform::Platform;
        let (_tmp, _pool, mut actor, mut rx, _blocked) =
            crate::blocking::test_support::setup().await;
        let instance_id = PluginInstanceId::new("plugin-untracked-noop");
        if !register_proxy_plugin(&actor, Uid(1000), instance_id).await {
            eprintln!(
                "skipping tick_untracked_registered_plugin_is_silent_noop: dbus-daemon not available"
            );
            return;
        }

        // When 6 minutes pass and the Flush tick fires, then no
        // probe is attempted against the unreachable proxy plugin:
        // registration survives and nothing is emitted.
        actor.clock.advance(Duration::minutes(6));
        actor
            .handle_internal_event(InternalEvent::Flush(None), "test tick")
            .await;
        assert!(
            actor
                .platform
                .registry()
                .read()
                .await
                .registered_uids()
                .contains(&Uid(1000)),
            "untracked registered plugin tick must not probe/unregister"
        );
        let signals = drain_signals(&mut rx);
        assert!(
            !signals
                .iter()
                .any(|s| matches!(s, DaemonSignal::UsageUpdated { .. })),
            "untracked tick must skip silently: {signals:?}"
        );
    }

    /// Given tracked focus confirmed 8 minutes ago and a registered
    /// (proxy-only, unreachable) plugin, when the Flush tick fires,
    /// then the tracked entry is evaluated and UsageUpdated emitted
    /// without any probe, at any age: the tick never re-queries the
    /// plugin, so the unreachable proxy is never probed/unregistered.
    #[tokio::test]
    async fn tracked_focus_evaluates_while_plugin_registered_without_probe() {
        use crate::platform::Platform;
        let (_tmp, _pool, mut actor, mut rx, _blocked) =
            crate::blocking::test_support::setup().await;
        actor
            .handle_event(app_focus_event("firefox", Uid(1000)))
            .await;
        drain_signals(&mut rx);
        let instance_id = PluginInstanceId::new("plugin-stale-tracked");
        if !register_proxy_plugin(&actor, Uid(1000), instance_id).await {
            eprintln!(
                "skipping tracked_focus_evaluates_while_plugin_registered_without_probe: dbus-daemon not available"
            );
            return;
        }

        // When 8 minutes pass and the Flush tick fires, then the
        // tracked entry (8min old) evaluates + emits, no probe
        // against the unreachable proxy.
        actor.clock.advance(Duration::minutes(8));
        actor
            .handle_internal_event(InternalEvent::Flush(None), "test tick")
            .await;
        assert!(
            actor
                .platform
                .registry()
                .read()
                .await
                .registered_uids()
                .contains(&Uid(1000)),
            "tracked plugin must not be probed/unregistered by the tick"
        );
        let signals = drain_signals(&mut rx);
        assert!(
            signals
                .iter()
                .any(|s| matches!(s, DaemonSignal::UsageUpdated { uid: Uid(1000) })),
            "tracked tick must emit UsageUpdated: {signals:?}"
        );
    }

    /// Given tracked focus, when a plugin (re-)registration for the
    /// uid is delivered, then tracked focus is cleared and the next
    /// tick evaluation skips silently (the new instance's
    /// registration resync re-seeds from its signals).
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
        actor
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
            let conn = pool.client().await.expect("client");
            CategoryDao::upsert_app_category(
                &conn,
                "firefox".to_string(),
                Category::Entertainment,
                1000,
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
        refocus_after_unfocus(&mut actor, app_focus_event("firefox", Uid(1000))).await;
        assert_eq!(
            app_blocked_transitions(&drain_signals(&mut rx)),
            vec![(Uid(1000), true)]
        );
    }

    /// Register a proxy-only fake bridge instance (for registry-state
    /// assertions in apply-level tests). False when no private bus is
    /// available to build a proxy; callers skip with a message.
    async fn register_proxy_bridge(
        bridge_registry: &Arc<RwLock<crate::dbus::BridgeRegistry>>,
        uid: Uid,
        instance_id: PluginInstanceId,
    ) -> bool {
        use crate::blocking::test_support::{bridge_proxy_at, spawn_private_bus};
        let Some(bus) = spawn_private_bus() else {
            return false;
        };
        let Some(proxy) = bridge_proxy_at(bus.address()).await else {
            return false;
        };
        bridge_registry
            .write()
            .await
            .register(instance_id, uid, proxy);
        true
    }

    /// Register a proxy-only fake plugin instance (for ping-fresh
    /// tick tests). False when no private bus is available to build
    /// a proxy; callers skip with a message. The bus is dropped on
    /// return, leaving the proxy unreachable: a tick probe would
    /// fail, so surviving registration proves no probe was attempted.
    async fn register_proxy_plugin(
        actor: &TestActor,
        uid: Uid,
        instance_id: PluginInstanceId,
    ) -> bool {
        use crate::blocking::test_support::{plugin_proxy_at, spawn_private_bus};
        use crate::platform::Platform;
        let Some(bus) = spawn_private_bus() else {
            return false;
        };
        let Some(proxy) = plugin_proxy_at(bus.address()).await else {
            return false;
        };
        actor
            .platform
            .registry()
            .write()
            .await
            .register(instance_id, uid, proxy);
        true
    }

    #[tokio::test]
    async fn bridge_registered_flushes_and_clears_tracked_domain() {
        use crate::blocking::test_support::setup;
        // Given a blocked focused domain.
        let (_tmp, pool, mut actor, mut rx, blocked_domains) = setup().await;
        create_domain_policy(&actor, "example.com", Effect::Block, 100, 0).await;
        actor.handle_event(focus("www.example.com")).await;
        domain_signals(&mut rx);

        // When 90s pass and the bridge (re-)registers, Then elapsed is
        // flushed, tracking is empty, and the blocked map is untouched.
        actor.clock.advance(Duration::seconds(90));
        actor
            .handle_internal_event(
                InternalEvent::BridgeRegistered { uid: Uid(1000) },
                "test bridge registration",
            )
            .await;

        assert_eq!(closed_domain_millis(&pool, "www.example.com").await, 90_000);
        assert!(actor.current_domains.is_empty());
        let blocks = blocked_domains.read().await;
        assert!(blocks.get(&Uid(1000)).is_some_and(|per_user| {
            per_user.contains_key(&DomainPattern::new("www.example.com").unwrap())
        }));
        drop(blocks);
        assert!(domain_signals(&mut rx).is_empty());
    }

    async fn assert_app_event_stops_domain_accrual(event: PlatformEvent) {
        use crate::blocking::test_support::setup;
        // Given a focused domain accruing for 60s.
        let (_tmp, pool, mut actor, _rx, _blocked) = setup().await;
        actor.handle_event(focus("example.com")).await;
        actor.clock.advance(Duration::seconds(60));

        // When the app-level idle-class event arrives, Then accrual
        // stops at that instant. Resume alone does not restart it
        // (accrual restarts only on the next DomainFocus signal or
        // registration resync); the tick adds nothing.
        actor.handle_event(event).await;
        assert_eq!(closed_domain_millis(&pool, "example.com").await, 60_000);
        assert!(actor.current_domains.is_empty());

        actor
            .handle_event(PlatformEvent::Resume { uid: Uid(1000) })
            .await;
        actor.clock.advance(Duration::minutes(10));
        actor
            .handle_internal_event(InternalEvent::Flush(None), "test tick")
            .await;
        assert_eq!(closed_domain_millis(&pool, "example.com").await, 60_000);
        assert!(actor.current_domains.is_empty());
    }

    #[tokio::test]
    async fn idle_stops_domain_accrual() {
        assert_app_event_stops_domain_accrual(PlatformEvent::Idle { uid: Uid(1000) }).await;
    }

    #[tokio::test]
    async fn locked_stops_domain_accrual() {
        assert_app_event_stops_domain_accrual(PlatformEvent::Locked { uid: Uid(1000) }).await;
    }

    /// Given a tracked domain and no registered bridge (empty
    /// registry), when the Flush tick fires, then the tracked
    /// domain is forgotten with unfocus semantics (elapsed flushed,
    /// blocked entry cleared, `DomainBlocked(false)` emitted) instead
    /// of fail-open evaluation that keeps accruing forever. Age is
    /// irrelevant: the forget happens even at 60s of tracked age,
    /// because with no live bridge there is nothing to trust.
    #[tokio::test]
    async fn tick_tracked_without_bridge_forgets_domain() {
        use crate::blocking::test_support::setup;
        let (_tmp, pool, mut actor, mut rx, blocked_domains) = setup().await;
        create_domain_policy(&actor, "example.com", Effect::Block, 100, 0).await;
        actor.handle_event(focus("example.com")).await;
        assert!(
            blocked_domains
                .read()
                .await
                .get(&Uid(1000))
                .is_some_and(|per_user| {
                    per_user.contains_key(&DomainPattern::new("example.com").unwrap())
                }),
            "blocked entry present before tick"
        );
        domain_signals(&mut rx);
        assert!(
            actor
                .bridge_registry
                .read()
                .await
                .registered_uids()
                .is_empty(),
            "no bridge registered for the uid"
        );

        actor.clock.advance(Duration::seconds(60));
        actor
            .handle_internal_event(InternalEvent::Flush(None), "test tick")
            .await;

        assert!(
            actor.current_domains.is_empty(),
            "tracked domain with no bridge must be forgotten, not kept accruing"
        );
        assert_eq!(closed_domain_millis(&pool, "example.com").await, 60_000);
        assert!(
            blocked_domains
                .read()
                .await
                .get(&Uid(1000))
                .is_none_or(|per_user| per_user.is_empty()),
            "blocked entry cleared per ForgetUnfocused"
        );
        assert_eq!(
            domain_signals(&mut rx),
            vec![(
                Uid(1000),
                DomainPattern::new("example.com").unwrap(),
                false,
                BlockReason::DomainBlock,
            )]
        );

        // And no further accrual happens after forgetting.
        actor.clock.advance(Duration::minutes(5));
        actor
            .handle_internal_event(InternalEvent::Flush(None), "test tick")
            .await;
        assert_eq!(closed_domain_millis(&pool, "example.com").await, 60_000);
        assert!(actor.current_domains.is_empty());
    }

    /// Given a tracked domain whose bridge is registered, when the
    /// clock jumps 2 hours in one step and the Flush tick fires,
    /// then the single flush credits exactly the 5-minute cap (not
    /// the whole gap) and the domain stays tracked; a following
    /// normal 60s tick credits its full 60s on top.
    #[tokio::test]
    async fn tick_flush_across_two_hour_gap_credits_at_most_five_minutes() {
        use crate::blocking::test_support::setup_with_bridge_registry;
        let bridge_registry = Arc::new(RwLock::new(crate::dbus::BridgeRegistry::new()));
        let instance_id = PluginInstanceId::new("bridge-flush-cap");
        if !register_proxy_bridge(&bridge_registry, Uid(1000), instance_id).await {
            eprintln!(
                "skipping tick_flush_across_two_hour_gap_credits_at_most_five_minutes: dbus-daemon not available"
            );
            return;
        }
        let (_tmp, pool, mut actor, _rx, _blocked) =
            setup_with_bridge_registry(bridge_registry).await;
        actor.handle_event(focus("example.com")).await;

        actor.clock.advance(Duration::hours(2));
        actor
            .handle_internal_event(InternalEvent::Flush(None), "test tick")
            .await;
        assert_eq!(
            closed_domain_millis(&pool, "example.com").await,
            300_000,
            "single 2h-gap flush must credit at most MAX_FLUSH_CREDIT_MS (5min)"
        );
        assert!(
            actor.current_domains.contains_key(&Uid(1000)),
            "tracked domain with registered bridge stays tracked across the gap"
        );

        actor.clock.advance(Duration::seconds(60));
        actor
            .handle_internal_event(InternalEvent::Flush(None), "test tick")
            .await;
        assert_eq!(
            closed_domain_millis(&pool, "example.com").await,
            360_000,
            "normal 60s flush credits its full elapsed on top of the capped gap"
        );
    }

    /// Shared recorder for `NotifyUser(title, body)` calls a fake
    /// plugin/bridge receives.
    type NotifyRecorder = Arc<std::sync::Mutex<Vec<(String, String)>>>;

    /// Fake bridge object server: answers `GetCurrentDomain` with a
    /// fixed Focus payload, records `NotifyUser` calls, and emits no
    /// signal ever.
    struct FakeBridge {
        domain: String,
        notify_calls: NotifyRecorder,
        /// When true, `NotifyUser` replies with a D-Bus error after
        /// recording the attempt (error-path tests flip this live).
        fail_notify: Arc<AtomicBool>,
    }

    #[zbus::interface(name = "org.wellbeing.v1.Bridge")]
    impl FakeBridge {
        async fn notify_user(&self, title: String, body: String) -> Result<(), zbus::fdo::Error> {
            self.notify_calls
                .lock()
                .expect("notify recorder")
                .push((title, body));
            if self.fail_notify.load(Ordering::SeqCst) {
                return Err(zbus::fdo::Error::Failed(
                    "NotifyUser unavailable (fake bridge)".to_string(),
                ));
            }
            Ok(())
        }

        async fn get_current_domain(&self) -> zvariant::OwnedValue {
            // The daemon proxy reads an `OwnedValue`, so the reply is
            // a Variant wrapping the `(usu)` struct — the same wire
            // shape as the plugin's `GetFocusState`.
            let structure = zvariant::Value::Structure(zvariant::Structure::from((
                0u32,
                self.domain.as_str(),
                7u32,
            )));
            zvariant::OwnedValue::try_from(zvariant::Value::Value(Box::new(structure)))
                .expect("probe payload")
        }
    }

    #[zbus::proxy(
        interface = "org.wellbeing.v1.Controller",
        default_path = "/org/wellbeing/Controller"
    )]
    trait DaemonControllerClient {
        fn register_bridge(&self) -> zbus::Result<()>;
    }

    fn live_test_uid() -> Uid {
        Uid(nix::unistd::geteuid().as_raw())
    }

    async fn connect_at(address: &str) -> zbus::Connection {
        zbus::connection::Builder::address(address)
            .expect("address builder")
            .build()
            .await
            .expect("connect to private bus")
    }

    async fn serve_fake_bridge(
        address: &str,
        domain: &str,
        notify_calls: NotifyRecorder,
        fail_notify: Arc<AtomicBool>,
    ) -> zbus::Connection {
        let conn = connect_at(address).await;
        conn.object_server()
            .at(
                BRIDGE_OBJECT_PATH,
                FakeBridge {
                    domain: domain.to_string(),
                    notify_calls,
                    fail_notify,
                },
            )
            .await
            .expect("serve fake bridge");
        conn.request_name(BRIDGE_INTERFACE)
            .await
            .expect("own bridge name");
        conn
    }

    /// Fake plugin object server: records every `NotifyUser` call.
    struct FakePlugin {
        notify_calls: NotifyRecorder,
        /// When true, `NotifyUser` replies with a D-Bus error after
        /// recording the attempt (error-path tests flip this live).
        fail_notify: Arc<AtomicBool>,
    }

    #[zbus::interface(name = "org.wellbeing.v1.Plugin")]
    impl FakePlugin {
        async fn notify_user(&self, title: String, body: String) -> Result<(), zbus::fdo::Error> {
            self.notify_calls
                .lock()
                .expect("notify recorder")
                .push((title, body));
            if self.fail_notify.load(Ordering::SeqCst) {
                return Err(zbus::fdo::Error::Failed(
                    "NotifyUser unavailable (fake plugin)".to_string(),
                ));
            }
            Ok(())
        }
    }

    async fn serve_fake_plugin(
        address: &str,
        notify_calls: NotifyRecorder,
        fail_notify: Arc<AtomicBool>,
    ) -> zbus::Connection {
        let conn = connect_at(address).await;
        conn.object_server()
            .at(
                PLUGIN_OBJECT_PATH,
                FakePlugin {
                    notify_calls,
                    fail_notify,
                },
            )
            .await
            .expect("serve fake plugin");
        conn.request_name(PLUGIN_INTERFACE)
            .await
            .expect("own plugin name");
        conn
    }

    async fn serve_daemon_interface(
        address: &str,
        actor: &TestActor,
        pool: &DbPool,
        blocked_domains: crate::dbus::domain::BlockedDomainsMap,
    ) -> (
        zbus::Connection,
        tokio::sync::mpsc::Receiver<PlatformEvent>,
        tokio::sync::mpsc::Receiver<DaemonSignal>,
    ) {
        use crate::platform::Platform;
        let conn = connect_at(address).await;
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(256);
        let (signal_tx, signal_rx) = tokio::sync::mpsc::channel(256);
        let interface = crate::dbus::DaemonInterface::new(crate::dbus::DaemonInterfaceConfig {
            policy_repo: crate::policy::data::PolicyRepo::new(pool.clone()),
            categorization_repo: crate::categorization::data::CategorizationRepo::new(pool.clone()),
            reports_repo: crate::reports::data::ReportsRepo::new(pool.clone()),
            registry: actor.platform.registry(),
            bridge_registry: actor.bridge_registry.clone(),
            event_tx,
            blocked_apps: Arc::new(RwLock::new(HashMap::new())),
            blocked_domains,
            tokio_handle: tokio::runtime::Handle::current(),
            policy_tx: actor.policy_mutation_handle(),
            signal_tx,
        });
        conn.object_server()
            .at(DAEMON_OBJECT_PATH, interface)
            .await
            .expect("serve daemon interface");
        conn.request_name(DAEMON_BUS_NAME)
            .await
            .expect("own controller name");
        (conn, event_rx, signal_rx)
    }

    async fn register_fake_bridge(server: &zbus::Connection) {
        let proxy = DaemonControllerClientProxy::builder(server)
            .destination(DAEMON_BUS_NAME)
            .expect("controller destination")
            .build()
            .await
            .expect("controller proxy");
        proxy.register_bridge().await.expect("RegisterBridge");
    }

    async fn emit_and_pump_domain_focus(
        server: &zbus::Connection,
        events: &mut tokio::sync::mpsc::Receiver<PlatformEvent>,
        actor: &mut TestActor,
        domain: &str,
    ) {
        // The subscription installs asynchronously after the
        // RegisterBridge reply; re-emit (bounded) until forwarded.
        for _ in 0..50 {
            server
                .emit_signal(
                    None::<&str>,
                    BRIDGE_OBJECT_PATH,
                    BRIDGE_INTERFACE,
                    DOMAIN_EVENT_SIGNAL,
                    &(0u32, domain.to_string(), 7u32),
                )
                .await
                .expect("emit DomainEvent");
            match tokio::time::timeout(std::time::Duration::from_millis(200), events.recv()).await {
                Ok(Some(event)) => {
                    actor.handle_event(event).await;
                    return;
                }
                _ => continue,
            }
        }
        panic!("fake bridge DomainEvent never forwarded to the actor");
    }

    #[tokio::test]
    async fn tick_without_tracked_domain_does_not_probe_live_bridge() {
        use crate::blocking::test_support::{setup_with_bridge_registry, spawn_private_bus};
        // Given a fake bridge serving a probe answer (no signals),
        // registered through the real RegisterBridge on a private bus.
        let Some(bus) = spawn_private_bus() else {
            eprintln!(
                "skipping tick_without_tracked_domain_does_not_probe_live_bridge: dbus-daemon not available"
            );
            return;
        };
        let bridge_registry = Arc::new(RwLock::new(crate::dbus::BridgeRegistry::new()));
        let (_tmp, pool, mut actor, _rx, blocked_domains) =
            setup_with_bridge_registry(bridge_registry.clone()).await;
        let server = serve_fake_bridge(
            bus.address(),
            "example.com",
            Arc::new(std::sync::Mutex::new(Vec::new())),
            Arc::new(AtomicBool::new(false)),
        )
        .await;
        let (_daemon_conn, _events, _signals) =
            serve_daemon_interface(bus.address(), &actor, &pool, blocked_domains).await;
        register_fake_bridge(&server).await;
        let uid = live_test_uid();
        assert!(bridge_registry.read().await.contains_uid(&uid));

        // When the clock passes and the tick fires, Then the tick
        // does NOT probe the live bridge: nothing is seeded (the
        // fake bridge would have answered example.com), the bridge
        // stays registered, and no usage is credited. Seeding is
        // the bridge's registration resync, not the tick.
        actor.clock.advance(Duration::minutes(6));
        actor
            .handle_internal_event(InternalEvent::Flush(None), "test tick")
            .await;

        assert!(bridge_registry.read().await.contains_uid(&uid));
        assert!(
            !actor.current_domains.contains_key(&uid),
            "untracked tick must not seed domain tracking via a probe"
        );
        assert_eq!(closed_domain_millis_for(&pool, uid, "example.com").await, 0);
    }

    #[tokio::test]
    async fn bridge_disconnect_live_unregisters_and_forgets_domain() {
        use crate::blocking::test_support::{setup_with_bridge_registry, spawn_private_bus};
        // Given a tracked domain seeded via a real DomainEvent signal
        // from the fake bridge.
        let Some(bus) = spawn_private_bus() else {
            eprintln!(
                "skipping bridge_disconnect_live_unregisters_and_forgets_domain: dbus-daemon not available"
            );
            return;
        };
        let bridge_registry = Arc::new(RwLock::new(crate::dbus::BridgeRegistry::new()));
        let (_tmp, pool, mut actor, _rx, blocked_domains) =
            setup_with_bridge_registry(bridge_registry.clone()).await;
        let mut server = Some(
            serve_fake_bridge(
                bus.address(),
                "example.com",
                Arc::new(std::sync::Mutex::new(Vec::new())),
                Arc::new(AtomicBool::new(false)),
            )
            .await,
        );
        let (_daemon_conn, mut events, _signals) =
            serve_daemon_interface(bus.address(), &actor, &pool, blocked_domains).await;
        register_fake_bridge(server.as_ref().expect("fake bridge connection")).await;
        let uid = live_test_uid();
        assert!(bridge_registry.read().await.contains_uid(&uid));
        emit_and_pump_domain_focus(
            server.as_ref().expect("fake bridge connection"),
            &mut events,
            &mut actor,
            "example.com",
        )
        .await;
        assert!(actor.current_domains.contains_key(&uid));

        // When the fake bridge disconnects, Then owner-watch
        // synthesizes DomainUnfocus and the forwarder cleanup
        // unregisters the instance; the tick then fail-opens with
        // no tracked entry left to accrue.
        server
            .take()
            .expect("fake bridge connection")
            .close()
            .await
            .expect("close fake bridge connection");
        actor.clock.advance(Duration::minutes(6));
        // Owner-watch synthesizes DomainUnfocus on disconnect; the
        // production actor loop pumps it immediately, this harness
        // pumps it here (at the advanced clock, keeping the elapsed
        // flush assertion below meaningful).
        for _ in 0..50 {
            match tokio::time::timeout(std::time::Duration::from_millis(200), events.recv()).await {
                Ok(Some(event)) => {
                    let is_unfocus =
                        matches!(event, PlatformEvent::DomainUnfocus { uid: u } if u == uid);
                    actor.handle_event(event).await;
                    if is_unfocus {
                        break;
                    }
                }
                _ => continue,
            }
        }
        actor
            .handle_internal_event(InternalEvent::Flush(None), "test tick")
            .await;

        assert!(!bridge_registry.read().await.contains_uid(&uid));
        assert!(!actor.current_domains.contains_key(&uid));
        // The single 6-minute flush at the synthesized unfocus is
        // capped at MAX_FLUSH_CREDIT_MS (5 minutes).
        assert_eq!(
            closed_domain_millis_for(&pool, uid, "example.com").await,
            300_000
        );
    }

    /// Given a fake bridge registering through the real
    /// `RegisterBridge`, when it registers and then disconnects,
    /// then the daemon-signal channel carries
    /// `BridgeStatusChanged{connected: true}` followed by
    /// `BridgeStatusChanged{connected: false}` for its uid.
    #[tokio::test]
    async fn bridge_register_and_disconnect_emit_bridge_status_changed() {
        use crate::blocking::test_support::{setup_with_bridge_registry, spawn_private_bus};
        let Some(bus) = spawn_private_bus() else {
            eprintln!(
                "skipping bridge_register_and_disconnect_emit_bridge_status_changed: dbus-daemon not available"
            );
            return;
        };
        let bridge_registry = Arc::new(RwLock::new(crate::dbus::BridgeRegistry::new()));
        let (_tmp, pool, actor, _rx, blocked_domains) =
            setup_with_bridge_registry(bridge_registry.clone()).await;
        let mut server = Some(
            serve_fake_bridge(
                bus.address(),
                "example.com",
                Arc::new(std::sync::Mutex::new(Vec::new())),
                Arc::new(AtomicBool::new(false)),
            )
            .await,
        );
        let (_daemon_conn, _events, mut signals) =
            serve_daemon_interface(bus.address(), &actor, &pool, blocked_domains).await;
        let uid = live_test_uid();

        async fn next_bridge_status(
            rx: &mut tokio::sync::mpsc::Receiver<DaemonSignal>,
            uid: Uid,
            connected: bool,
        ) -> bool {
            for _ in 0..50 {
                match tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await {
                    Ok(Some(signal)) => {
                        if matches!(
                            signal,
                            DaemonSignal::BridgeStatusChanged {
                                uid: u,
                                connected: c
                            } if u == uid && c == connected
                        ) {
                            return true;
                        }
                    }
                    Ok(None) => return false,
                    Err(_) => continue,
                }
            }
            false
        }

        // When the fake bridge registers, Then connected=true is
        // published on the daemon-signal channel.
        register_fake_bridge(server.as_ref().expect("fake bridge connection")).await;
        assert!(
            next_bridge_status(&mut signals, uid, true).await,
            "RegisterBridge must emit BridgeStatusChanged{{connected: true}}"
        );

        // When the fake bridge disconnects, Then the forwarder
        // cleanup unregisters it and connected=false is published.
        server
            .take()
            .expect("fake bridge connection")
            .close()
            .await
            .expect("close fake bridge connection");
        assert!(
            next_bridge_status(&mut signals, uid, false).await,
            "bridge disconnect must emit BridgeStatusChanged{{connected: false}}"
        );
        assert!(!bridge_registry.read().await.contains_uid(&uid));
    }

    /// Given bridge A registered and counted `true`, when bridge B
    /// registers for the same uid (replacing A — which cancels A's
    /// forwarding and runs A's cleanup), then A's cleanup re-reads
    /// the registry and emits `true` again (B is live), never a
    /// lying `false`; disconnecting A afterwards changes nothing.
    #[tokio::test]
    async fn stale_bridge_cleanup_emits_true_while_replacement_lives() {
        use crate::blocking::test_support::{setup_with_bridge_registry, spawn_private_bus};
        let Some(bus) = spawn_private_bus() else {
            eprintln!(
                "skipping stale_bridge_cleanup_emits_true_while_replacement_lives: dbus-daemon not available"
            );
            return;
        };
        let bridge_registry = Arc::new(RwLock::new(crate::dbus::BridgeRegistry::new()));
        let (_tmp, pool, actor, _rx, blocked_domains) =
            setup_with_bridge_registry(bridge_registry.clone()).await;
        let mut server_a = Some(
            serve_fake_bridge(
                bus.address(),
                "example.com",
                Arc::new(std::sync::Mutex::new(Vec::new())),
                Arc::new(AtomicBool::new(false)),
            )
            .await,
        );
        let (_daemon_conn, _events, mut signals) =
            serve_daemon_interface(bus.address(), &actor, &pool, blocked_domains).await;
        let uid = live_test_uid();

        // Count BridgeStatusChanged emissions for `uid` until `want`
        // trues arrived or the bounded wait expires; record any false.
        async fn count_bridge_status(
            rx: &mut tokio::sync::mpsc::Receiver<DaemonSignal>,
            uid: Uid,
            want_true: usize,
        ) -> (usize, bool) {
            let (mut trues, mut saw_false) = (0, false);
            let mut idle_rounds = 0u32;
            for _ in 0..50 {
                if trues >= want_true || idle_rounds >= 10 {
                    break;
                }
                match tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await {
                    Ok(Some(DaemonSignal::BridgeStatusChanged { uid: u, connected }))
                        if u == uid =>
                    {
                        idle_rounds = 0;
                        if connected {
                            trues += 1;
                        } else {
                            saw_false = true;
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => {
                        idle_rounds += 1;
                        continue;
                    }
                }
            }
            (trues, saw_false)
        }

        // Register A: one `true`.
        register_fake_bridge(server_a.as_ref().expect("bridge A connection")).await;
        let (trues, saw_false) = count_bridge_status(&mut signals, uid, 1).await;
        assert_eq!((trues, saw_false), (1, false));

        // Register B (plain connection, same uid): B's own `true`
        // plus A's cancellation cleanup re-reading `true` = 2 more.
        let conn_b = connect_at(bus.address()).await;
        register_fake_bridge(&conn_b).await;
        let (trues, saw_false) = count_bridge_status(&mut signals, uid, 2).await;
        assert_eq!(
            (trues, saw_false),
            (2, false),
            "stale A cleanup must emit true (replacement B live), never false"
        );
        assert!(bridge_registry.read().await.contains_uid(&uid));

        // Disconnecting the stale A afterwards changes nothing: B is
        // still the registered bridge and no `false` is emitted.
        server_a
            .take()
            .expect("bridge A connection")
            .close()
            .await
            .expect("close bridge A connection");
        let (_, saw_false) = count_bridge_status(&mut signals, uid, usize::MAX).await;
        assert!(!saw_false, "stale bridge disconnect must not emit false");
        assert!(bridge_registry.read().await.contains_uid(&uid));
    }
}
