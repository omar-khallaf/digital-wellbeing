//! D-Bus [`#[interface]`](zbus::interface) method handlers for `DaemonInterface`.
//!
//! This module is split from the single `methods.rs` into a directory with
//! sub-module helpers for plugin registration (`plugin_handlers`),
//! policy CRUD authorization (`policy_handlers`), and query helpers
//! (`query_handlers`).

mod plugin_handlers;
mod policy_handlers;
mod query_handlers;

use wellbeing_core::{
    AppCategoryRow, AppClass, AppUsageSummary, BlockedAppEntry, BlockedDomainEntry, Category,
    CategoryUsageSummary, DateTotal, DayEventRow, DomainUsageSummary, PluginInstanceId, PolicyData,
    PolicyInput, PreMidnightSeed, TitleUsageSummary, Uid,
};
use zbus::fdo;
use zbus::interface;

use crate::platform::PlatformEvent;
use crate::platform::linux::{BridgeProxy, PluginManagerProxy, PluginRegistry};

use super::controller::DaemonInterface;
use super::core::require_root;
use super::signals;
use crate::signal::DaemonSignal;

#[interface(name = "org.wellbeing.v1.Controller")]
impl DaemonInterface {
    async fn list_policies(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<Vec<PolicyData>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        self.list_for_owner(caller).await
    }

    async fn list_policies_for_user(
        &self,
        uid: u32,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<Vec<PolicyData>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        require_root(caller)?;
        self.list_for_owner(Uid(uid)).await
    }

    async fn create_policy(
        &self,
        input: PolicyInput,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<wellbeing_core::PolicyId> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        self.create_for_owner(conn, caller, caller, input).await
    }

    async fn create_policy_for_user(
        &self,
        input: PolicyInput,
        uid: u32,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<wellbeing_core::PolicyId> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        require_root(caller)?;
        self.create_for_owner(conn, Uid(uid), caller, input).await
    }

    async fn update_policy(
        &self,
        id: wellbeing_core::PolicyId,
        input: PolicyInput,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<()> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        let owner_id =
            policy_handlers::verify_policy_owner(&self.policy_repo, id.0 as i32, caller).await?;
        self.update_for_owner(conn, Uid(owner_id as u32), id, input)
            .await
    }

    async fn update_policy_for_user(
        &self,
        id: wellbeing_core::PolicyId,
        input: PolicyInput,
        uid: u32,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<()> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        require_root(caller)?;
        let owner = policy_handlers::verify_policy_owner_for_target(
            &self.policy_repo,
            id.0 as i32,
            Uid(uid),
        )
        .await?;
        self.update_for_owner(conn, owner, id, input).await
    }

    async fn delete_policy(
        &self,
        id: wellbeing_core::PolicyId,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<()> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        let owner_id =
            policy_handlers::verify_policy_owner(&self.policy_repo, id.0 as i32, caller).await?;
        self.delete_for_owner(conn, Uid(owner_id as u32), id).await
    }

    async fn delete_policy_for_user(
        &self,
        id: wellbeing_core::PolicyId,
        uid: u32,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<()> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        require_root(caller)?;
        let owner = policy_handlers::verify_policy_owner_for_target(
            &self.policy_repo,
            id.0 as i32,
            Uid(uid),
        )
        .await?;
        self.delete_for_owner(conn, owner, id).await
    }

    async fn register_plugin(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<()> {
        let sender_str = header
            .sender()
            .ok_or_else(|| fdo::Error::Failed("no sender".into()))?
            .to_owned();
        let uid = self.auth_cache.authenticate(conn, header).await?;
        let instance = PluginInstanceId::new(&sender_str);

        let builder = PluginManagerProxy::builder(conn)
            .destination(sender_str)
            .map_err(|_| fdo::Error::Failed("plugin proxy creation failed".into()))?;
        let proxy = builder
            .build()
            .await
            .map_err(|_| fdo::Error::Failed("plugin proxy build failed".into()))?;

        let instance_clone = instance.clone();
        {
            let mut reg = self.registry.write().await;
            reg.register(instance, uid, proxy);
        }
        // A (re-)registration replaces any previous plugin instance
        // for this uid: its tracked focus may predate a focus change
        // that happened while the old instance was down, so the
        // enforcer drops it and reseeds from the plugin's resync
        // re-emit. try_send: if the internal channel is momentarily
        // full, the resync still reseeds tracking, whereas awaiting
        // here would delay the RegisterPlugin reply behind a wedged
        // enforcer.
        let _ = self
            .policy_tx
            .try_send(crate::blocking::InternalEvent::PluginRegistered { uid });

        // IMPORTANT: the forwarding loop runs in a spawned task instead of
        // inline — the previous inline design caused the D-Bus handler to
        // block forever, timing out the plugin's RegisterPlugin call with
        // [org.freedesktop.DBus.Error.NoReply].
        //
        // Match-before-reply, owner-watch first: its match is
        // established before the `Event` match and both before
        // the reply below, so a plugin death between the two
        // `AddMatch` round-trips is queued by the bus, not lost
        // (the `Event` stream does not end on peer disconnect),
        // and the resync emit on the reply can never race match
        // establishment.
        PluginRegistry::spawn_owner_watch(
            &self.tokio_handle,
            self.registry.clone(),
            conn.clone(),
            instance_clone.clone(),
            uid,
        )
        .await;
        // Short guard: snapshot the subscription essentials, drop
        // the lock, then await match establishment without
        // blocking registry writers for the bus round-trip.
        let ev_rx = {
            let snapshot = {
                let reg = self.registry.read().await;
                reg.event_subscription(&instance_clone)
            };
            match snapshot {
                Some((sub_uid, proxy, cancel_forwarding)) => Some(
                    PluginRegistry::subscribe_signals(
                        &self.tokio_handle,
                        proxy,
                        sub_uid,
                        cancel_forwarding,
                    )
                    .await,
                ),
                None => None,
            }
        };

        if let Some(ev_rx) = ev_rx {
            let ev_tx = self.event_tx.clone();
            let cleanup_tx = self.event_tx.clone();
            let registry = self.registry.clone();
            let cleanup_instance = instance_clone.clone();
            let handle = self.tokio_handle.clone();
            plugin_handlers::spawn_event_forwarder_with_cleanup(
                handle,
                ev_rx,
                ev_tx,
                move || async move {
                    // Runs only after the forwarder has drained
                    // every queued event in order. Fence + claim
                    // under one write lock: synthesize exactly one
                    // Unfocus iff this instance still owns the uid
                    // mapping and its guarded unregister removes
                    // it. Replacement/tick unregisters already
                    // removed the mapping, so their cleanups are
                    // silent; the owner-watch never synthesizes
                    // itself (it only cancels forwarding).
                    let claimed = {
                        let mut reg = registry.write().await;
                        reg.instance_for_uid(uid).as_ref() == Some(&cleanup_instance)
                            && reg.unregister(&cleanup_instance).is_some()
                    };
                    if claimed {
                        cleanup_tx.send(PlatformEvent::Unfocus { uid }).await.ok();
                    }
                },
            );
        }

        Ok(())
    }

    async fn register_bridge(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<()> {
        let sender_str = header
            .sender()
            .ok_or_else(|| fdo::Error::Failed("no sender".into()))?
            .to_owned();
        let uid = self.auth_cache.authenticate(conn, header).await?;
        let instance = PluginInstanceId::new(&sender_str);

        let builder = BridgeProxy::builder(conn)
            .destination(sender_str)
            .map_err(|_| fdo::Error::Failed("bridge proxy creation failed".into()))?;
        let proxy = builder
            .build()
            .await
            .map_err(|_| fdo::Error::Failed("bridge proxy build failed".into()))?;

        let instance_clone = instance.clone();
        let connected = {
            let mut reg = self.bridge_registry.write().await;
            reg.register(instance, uid, proxy);
            // Post-call registry truth, not an assumed `true`.
            reg.contains_uid(&uid)
        };
        crate::signal::send_transition(
            &self.signal_tx,
            DaemonSignal::BridgeStatusChanged { uid, connected },
        )
        .await;
        // A (re-)registration replaces any previous bridge instance
        // for this uid: its tracked domain may predate a tab change
        // that happened while the old instance was down, so the
        // enforcer flushes and clears it and reseeds from the bridge
        // resync re-emit. try_send for the same non-blocking reason
        // as RegisterPlugin: if the internal channel is momentarily
        // full, the resync still reseeds tracking, whereas awaiting
        // here would delay the RegisterBridge reply behind a wedged
        // enforcer.
        let _ = self
            .policy_tx
            .try_send(crate::blocking::InternalEvent::BridgeRegistered { uid });

        // Forward in a spawned task (same pattern as register_plugin):
        // inline forwarding would block the RegisterBridge reply.
        // Awaited so both matches are established before the reply
        // can trigger the bridge's resync re-emit (match-before-reply).
        // Short guard: snapshot first, drop the lock, then await
        // match establishment without blocking registry writers.
        let ev_rx = {
            let snapshot = {
                let reg = self.bridge_registry.read().await;
                reg.domain_subscription(&instance_clone)
            };
            match snapshot {
                Some((sub_uid, proxy, cancel_forwarding)) => Some(
                    crate::dbus::BridgeRegistry::subscribe_domain_events(
                        &self.tokio_handle,
                        self.bridge_registry.clone(),
                        conn.clone(),
                        instance_clone.clone(),
                        sub_uid,
                        proxy,
                        cancel_forwarding,
                    )
                    .await,
                ),
                None => None,
            }
        };

        if let Some(ev_rx) = ev_rx {
            let ev_tx = self.event_tx.clone();
            let handle = self.tokio_handle.clone();
            let registry = self.bridge_registry.clone();
            let cleanup_instance = instance_clone.clone();
            let signal_tx = self.signal_tx.clone();
            plugin_handlers::spawn_event_forwarder_with_cleanup(
                handle,
                ev_rx,
                ev_tx,
                move || async move {
                    registry.write().await.unregister(&cleanup_instance);
                    // Re-read after the mutation: cleanup of a stale
                    // instance must not report `false` while a
                    // replacement bridge for the uid is live.
                    let connected = registry.read().await.contains_uid(&uid);
                    crate::signal::send_transition(
                        &signal_tx,
                        DaemonSignal::BridgeStatusChanged { uid, connected },
                    )
                    .await;
                },
            );
        }

        Ok(())
    }

    async fn get_blocked_apps(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<BlockedAppEntry>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        let blocks = self.blocked_apps.read().await;
        let scope = match caller.0 {
            0 => None,
            _ => Some(caller),
        };
        Ok(query_handlers::blocked_entries_for(&blocks, scope))
    }

    async fn get_blocked_apps_for_user(
        &self,
        uid: u32,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<BlockedAppEntry>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        require_root(caller)?;
        let blocks = self.blocked_apps.read().await;
        Ok(query_handlers::blocked_entries_for(&blocks, Some(Uid(uid))))
    }

    async fn get_bridge_status(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<bool> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        Ok(self.bridge_registry.read().await.contains_uid(&caller))
    }

    async fn get_bridge_status_for_user(
        &self,
        uid: u32,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<bool> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        require_root(caller)?;
        Ok(self
            .bridge_registry
            .read()
            .await
            .contains_uid(&wellbeing_core::Uid(uid)))
    }

    async fn get_blocked_domains(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<BlockedDomainEntry>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        let blocks = self.blocked_domains.read().await;
        let scope = match caller.0 {
            0 => None,
            _ => Some(caller),
        };
        Ok(query_handlers::blocked_domains_for(&blocks, scope))
    }

    async fn get_blocked_domains_for_user(
        &self,
        uid: u32,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<BlockedDomainEntry>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        require_root(caller)?;
        let blocks = self.blocked_domains.read().await;
        Ok(query_handlers::blocked_domains_for(&blocks, Some(Uid(uid))))
    }

    async fn get_app_usage_summary(
        &self,
        start_date: String,
        end_date: String,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<AppUsageSummary>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        self.reports_repo
            .get_app_usage_summary(&start_date, &end_date, caller.0)
            .await
            .map_err(|e| query_handlers::map_err(e, "query failed"))
    }

    async fn get_app_usage_summary_for_user(
        &self,
        start_date: String,
        end_date: String,
        uid: u32,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<AppUsageSummary>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        require_root(caller)?;
        self.reports_repo
            .get_app_usage_summary(&start_date, &end_date, uid)
            .await
            .map_err(|e| query_handlers::map_err(e, "query failed"))
    }

    async fn get_domain_usage_range(
        &self,
        start_date: String,
        end_date: String,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<DomainUsageSummary>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        self.reports_repo
            .get_domain_usage_summary(&start_date, &end_date, caller.0)
            .await
            .map_err(|e| query_handlers::map_err(e, "query failed"))
    }

    async fn get_domain_usage_range_for_user(
        &self,
        start_date: String,
        end_date: String,
        uid: u32,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<DomainUsageSummary>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        require_root(caller)?;
        self.reports_repo
            .get_domain_usage_summary(&start_date, &end_date, uid)
            .await
            .map_err(|e| query_handlers::map_err(e, "query failed"))
    }

    async fn get_title_usage_summary(
        &self,
        start_date: String,
        end_date: String,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<TitleUsageSummary>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        self.reports_repo
            .get_title_usage_summary(&start_date, &end_date, caller.0)
            .await
            .map_err(|e| query_handlers::map_err(e, "query failed"))
    }

    async fn get_title_usage_summary_for_user(
        &self,
        start_date: String,
        end_date: String,
        uid: u32,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<TitleUsageSummary>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        require_root(caller)?;
        self.reports_repo
            .get_title_usage_summary(&start_date, &end_date, uid)
            .await
            .map_err(|e| query_handlers::map_err(e, "query failed"))
    }

    async fn get_category_usage_summary(
        &self,
        start_date: String,
        end_date: String,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<CategoryUsageSummary>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        self.reports_repo
            .get_category_usage_summary(&start_date, &end_date, caller.0)
            .await
            .map_err(|e| query_handlers::map_err(e, "query failed"))
    }

    async fn get_category_usage_summary_for_user(
        &self,
        start_date: String,
        end_date: String,
        uid: u32,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<CategoryUsageSummary>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        require_root(caller)?;
        self.reports_repo
            .get_category_usage_summary(&start_date, &end_date, uid)
            .await
            .map_err(|e| query_handlers::map_err(e, "query failed"))
    }

    async fn get_daily_bar_totals(
        &self,
        start_date: String,
        end_date: String,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<DateTotal>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        self.reports_repo
            .get_daily_bar_totals(&start_date, &end_date, caller.0)
            .await
            .map_err(|e| query_handlers::map_err(e, "query failed"))
    }

    async fn get_daily_bar_totals_for_user(
        &self,
        start_date: String,
        end_date: String,
        uid: u32,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<DateTotal>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        require_root(caller)?;
        self.reports_repo
            .get_daily_bar_totals(&start_date, &end_date, uid)
            .await
            .map_err(|e| query_handlers::map_err(e, "query failed"))
    }

    async fn get_day_events(
        &self,
        start_millis: i64,
        end_millis: i64,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<DayEventRow>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        self.reports_repo
            .get_day_events(caller, start_millis, end_millis)
            .await
            .map_err(|e| query_handlers::map_err(e, "query failed"))
    }

    async fn get_day_events_for_user(
        &self,
        uid: u32,
        start_millis: i64,
        end_millis: i64,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<DayEventRow>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        require_root(caller)?;
        self.reports_repo
            .get_day_events(Uid(uid), start_millis, end_millis)
            .await
            .map_err(|e| query_handlers::map_err(e, "query failed"))
    }

    async fn get_pre_midnight_seed(
        &self,
        before_millis: i64,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<PreMidnightSeed> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        self.reports_repo
            .get_pre_midnight_seed(caller, before_millis)
            .await
            .map_err(|e| query_handlers::map_err(e, "query failed"))
    }

    async fn get_pre_midnight_seed_for_user(
        &self,
        uid: u32,
        before_millis: i64,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<PreMidnightSeed> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        require_root(caller)?;
        self.reports_repo
            .get_pre_midnight_seed(Uid(uid), before_millis)
            .await
            .map_err(|e| query_handlers::map_err(e, "query failed"))
    }

    async fn list_categories(&self) -> fdo::Result<Vec<Category>> {
        self.categorization_repo
            .list_categories()
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "query failed");
                fdo::Error::Failed("internal error".into())
            })
    }

    async fn get_app_categories(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<Vec<AppCategoryRow>> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        self.categorization_repo
            .list_app_categories(caller)
            .await
            .map_err(|e| query_handlers::map_err(e, "query failed"))
    }

    async fn set_app_category(
        &self,
        app_class: String,
        category: wellbeing_core::Category,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> fdo::Result<()> {
        let caller = self.auth_cache.authenticate(conn, header).await?;
        // Validate app_class at the boundary — reject empty.
        let app_class = AppClass::new(&app_class)
            .map_err(|_| fdo::Error::InvalidArgs("invalid app_class (empty)".into()))?;
        self.categorization_repo
            .set_app_category(&app_class, category, caller)
            .await
            .map_err(|e| query_handlers::map_err(e, "update failed"))?;
        let _ = signals::policy_changed(conn, caller).await;
        // Category assignments feed policy evaluation: invalidate the
        // enforcer's per-owner caches through the same internal event
        // policy CRUD uses.
        let _ = self
            .policy_tx
            .send(crate::blocking::InternalEvent::PolicyChanged { owner_id: caller })
            .await;
        Ok(())
    }
}
