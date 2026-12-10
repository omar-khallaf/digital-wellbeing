//! Event handlers for [`EnforcerActor`].
//!
//! Every [`PlatformEvent`] is buffered as-is.  The plugin is the sole source
//! of truth for focus state; the daemon does not track `current_focus`.
//! Dedup (coalescing consecutive identical Focus events) is the plugin's
//! responsibility.
//!
//! On every `Focus`/`Block` event, the event's own payload is used directly
//! for evaluation instead of re-querying the plugin's `GetFocusState` D-Bus
//! method. This avoids a timing race where the compositor could switch
//! focus between signal receipt and method call. The periodic minute-ticker
//! (`evaluate_and_enforce`) still re-queries `GetFocusState` as it has no
//! event payload to work from.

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
        let app_class = event.app_class().cloned();

        self.event_buffer.push(event, self.clock.now());

        if should_evaluate
            && let Some(ref app_class) = app_class
            && let Err(e) = self
                .evaluate_and_apply(uid, app_class, self.clock.now())
                .await
        {
            warn!(error = %e, "Per-event evaluation failed");
        }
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
            let _ = self.signal_tx.send(DaemonSignal::DomainBlocked {
                uid,
                domain,
                blocked: false,
                reason: entry.reason,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use wellbeing_core::{
        AppClass, BlockReason, DomainPattern, Effect, PolicyInput, TargetType, Uid,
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
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<DaemonSignal>,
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
}
