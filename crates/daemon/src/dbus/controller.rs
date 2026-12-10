//! D-Bus interface controller — holds shared state and dependencies.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{RwLock, mpsc};
use wellbeing_core::{Clock, PluginInstanceId, Uid};

use futures::StreamExt;

use crate::blocking::InternalEvent;
use crate::categorization::data::CategorizationRepo;
use crate::platform::PlatformEvent;
use crate::platform::linux::{BridgeManagerProxy, PluginRegistry, parse_domain_event};
use crate::policy::data::PolicyRepo;
use crate::reports::data::ReportsRepo;

use super::domain::{BlockedAppsMap, BlockedDomainsMap};

/// Configuration bundle for constructing a [`DaemonInterface`].
///
/// All fields are required — use the struct literal directly:
/// ```ignore
/// DaemonInterface::new(DaemonInterfaceConfig {
///     policy_repo,
///     categorization_repo,
///     reports_repo,
///     registry,
///     event_tx: platform.event_tx(),
///     clock: Box::new(SystemClock),
///     blocked_apps,
///     blocked_domains,
///     tokio_handle: tokio::runtime::Handle::current(),
///     policy_tx,
/// })
/// ```
pub struct DaemonInterfaceConfig {
    pub policy_repo: PolicyRepo,
    pub categorization_repo: CategorizationRepo,
    pub reports_repo: ReportsRepo,
    pub registry: Arc<RwLock<PluginRegistry>>,
    pub event_tx: mpsc::Sender<PlatformEvent>,
    pub clock: Box<dyn Clock>,
    pub blocked_apps: BlockedAppsMap,
    pub blocked_domains: BlockedDomainsMap,
    pub tokio_handle: tokio::runtime::Handle,
    pub policy_tx: mpsc::Sender<InternalEvent>,
}

/// One registered bridge: authenticated uid plus its D-Bus proxy.
struct BridgeClient {
    uid: Uid,
    proxy: BridgeManagerProxy<'static>,
}

/// Registry tracking domain-bridge clients, mirroring `PluginRegistry`.
pub struct BridgeRegistry {
    clients: HashMap<PluginInstanceId, BridgeClient>,
    by_uid: HashMap<Uid, PluginInstanceId>,
}

impl BridgeRegistry {
    pub fn new() -> Self {
        Self {
            clients: HashMap::new(),
            by_uid: HashMap::new(),
        }
    }

    pub fn register(
        &mut self,
        instance_id: PluginInstanceId,
        uid: Uid,
        proxy: BridgeManagerProxy<'static>,
    ) {
        if let Some(old_id) = self.by_uid.insert(uid, instance_id.clone()) {
            self.clients.remove(&old_id);
            tracing::warn!(?uid, "replaced bridge instance");
        }
        self.clients
            .insert(instance_id.clone(), BridgeClient { uid, proxy });
        tracing::info!(?instance_id, ?uid, "bridge registered");
    }

    /// Whether a bridge is currently registered for `uid`.
    pub fn contains_uid(&self, uid: &Uid) -> bool {
        self.by_uid.contains_key(uid)
    }

    /// Remove a bridge registration; returns its uid when it was present.
    pub fn unregister(&mut self, instance_id: &PluginInstanceId) -> Option<Uid> {
        let client = self.clients.remove(instance_id)?;
        self.by_uid.remove(&client.uid);
        tracing::info!(?client.uid, "bridge unregistered");
        Some(client.uid)
    }

    /// Subscribe to a bridge's `DomainEvent` signals, parsed into
    /// [`PlatformEvent`]s. When the stream ends (bridge gone), a final
    /// `DomainUnfocus` is synthesized so the enforcer flushes usage.
    pub fn subscribe_domain_events(
        &self,
        instance_id: &PluginInstanceId,
        handle: &tokio::runtime::Handle,
    ) -> Option<tokio::sync::mpsc::Receiver<PlatformEvent>> {
        let client = self.clients.get(instance_id)?;
        let proxy = client.proxy.clone();
        let uid = client.uid;
        let (tx, rx) = tokio::sync::mpsc::channel::<PlatformEvent>(256);
        handle.spawn(async move {
            let mut stream = match proxy.receive_domain_event().await {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!("failed to subscribe DomainEvent signal: {e}");
                    return;
                }
            };
            while let Some(signal) = stream.next().await {
                match signal.args() {
                    Ok(args) => {
                        if let Some(event) =
                            parse_domain_event(args.tag, &args.domain, args.tab_id, uid)
                        {
                            tx.send(event).await.ok();
                        }
                    }
                    Err(e) => {
                        tracing::warn!(?uid, error = %e, "failed to deserialize DomainEvent args");
                    }
                }
            }
            tx.send(PlatformEvent::DomainUnfocus { uid }).await.ok();
        });
        Some(rx)
    }
}

/// The main D-Bus interface object, registered on the bus as
/// `org.wellbeing.v1.Controller`.
pub struct DaemonInterface {
    pub(crate) policy_repo: PolicyRepo,
    pub(crate) categorization_repo: CategorizationRepo,
    pub(crate) reports_repo: ReportsRepo,
    pub(crate) registry: Arc<RwLock<PluginRegistry>>,
    pub(crate) bridge_registry: Arc<RwLock<BridgeRegistry>>,
    pub(crate) event_tx: mpsc::Sender<PlatformEvent>,
    pub(crate) clock: Box<dyn Clock>,
    pub(crate) blocked_apps: BlockedAppsMap,
    pub(crate) blocked_domains: BlockedDomainsMap,
    pub(crate) policy_tx: mpsc::Sender<InternalEvent>,
    pub(crate) tokio_handle: tokio::runtime::Handle,
    /// Sender→uid resolutions for this serving connection (see
    /// `core::AuthCache`); fresh per interface instance, so the
    /// watchdog's re-acquired connection never inherits stale mappings.
    pub(crate) auth_cache: std::sync::Arc<super::core::AuthCache>,
}

impl DaemonInterface {
    pub fn new(config: DaemonInterfaceConfig) -> Self {
        let DaemonInterfaceConfig {
            policy_repo,
            categorization_repo,
            reports_repo,
            registry,
            event_tx,
            clock,
            blocked_apps,
            blocked_domains,
            tokio_handle,
            policy_tx,
        } = config;
        Self {
            policy_repo,
            categorization_repo,
            reports_repo,
            registry,
            bridge_registry: Arc::new(RwLock::new(BridgeRegistry::new())),
            event_tx,
            clock,
            blocked_apps,
            blocked_domains,
            policy_tx,
            tokio_handle,
            auth_cache: std::sync::Arc::new(super::core::AuthCache::default()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given a registry with a bridge recorded for uid 1000
    // When contains_uid is queried for 1000 and for 1001
    // Then only the registered uid reports a connected bridge.
    #[test]
    fn contains_uid_reports_registered_uid_only() {
        let mut registry = BridgeRegistry::new();
        registry
            .by_uid
            .insert(Uid(1000), PluginInstanceId::new("bridge-alive"));

        assert!(registry.contains_uid(&Uid(1000)));
        assert!(!registry.contains_uid(&Uid(1001)));
    }
}
