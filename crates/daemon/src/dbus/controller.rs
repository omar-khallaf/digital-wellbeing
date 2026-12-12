//! D-Bus interface controller — holds shared state and dependencies.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{RwLock, mpsc};
use tokio_util::sync::CancellationToken;
use wellbeing_core::{PluginInstanceId, Uid};

use futures::StreamExt;

use crate::blocking::InternalEvent;
use crate::categorization::data::CategorizationRepo;
use crate::platform::PlatformEvent;
use crate::platform::linux::{BridgeProxy, DomainEventStream, PluginRegistry, parse_domain_event};
use crate::policy::data::PolicyRepo;
use crate::reports::data::ReportsRepo;
use crate::signal::DaemonSignal;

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
///     bridge_registry,
///     event_tx: platform.event_tx(),
///     blocked_apps,
///     blocked_domains,
///     tokio_handle: tokio::runtime::Handle::current(),
///     policy_tx,
///     signal_tx,
/// })
/// ```
pub struct DaemonInterfaceConfig {
    pub policy_repo: PolicyRepo,
    pub categorization_repo: CategorizationRepo,
    pub reports_repo: ReportsRepo,
    pub registry: Arc<RwLock<PluginRegistry>>,
    pub bridge_registry: Arc<RwLock<BridgeRegistry>>,
    pub event_tx: mpsc::Sender<PlatformEvent>,
    pub blocked_apps: BlockedAppsMap,
    pub blocked_domains: BlockedDomainsMap,
    pub tokio_handle: tokio::runtime::Handle,
    pub policy_tx: mpsc::Sender<InternalEvent>,
    /// Forwarded to the D-Bus signal emit task (same bounded channel
    /// the enforcer emits on); bridge registration changes are
    /// published here as [`DaemonSignal::BridgeStatusChanged`].
    pub signal_tx: mpsc::Sender<DaemonSignal>,
}

/// `NameOwnerChanged` source for bridge-disconnect detection (mirror of
/// the watchdog's fdo proxy). zbus signal streams addressed to a unique
/// name do not end when that peer disconnects, so the forwarding loop
/// also watches the bridge unique name's owner changes directly.
#[zbus::proxy(
    default_service = "org.freedesktop.DBus",
    default_path = "/org/freedesktop/DBus",
    interface = "org.freedesktop.DBus"
)]
trait DBusFdo {
    #[zbus(signal)]
    fn name_owner_changed(
        &self,
        name: String,
        old_owner: String,
        new_owner: String,
    ) -> zbus::Result<()>;
}

/// One registered bridge: authenticated uid plus its D-Bus proxy.
struct BridgeClient {
    uid: Uid,
    proxy: BridgeProxy<'static>,
    /// Wall-clock millis of the bridge's last `PingBridge` (stamped
    /// at registration too: registering is itself a liveness proof,
    /// covering the ticks before the bridge's first periodic ping).
    /// The enforcer tick compares this against its clock, which is
    /// the system clock in production; a stamp ahead of the enforcer
    /// clock yields a negative age and is not trusted as fresh.
    last_ping_millis: i64,
    /// Termination token for this instance's forwarding task,
    /// created at registration and fired when this entry is removed
    /// from the registry (unregister or replacement). Per-entry, so
    /// cancelling a replaced instance never touches its successor.
    cancel_forwarding: CancellationToken,
}

/// Classified reply to a noted `PingBridge` from a sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PingReply {
    /// This sender is the registered bridge instance for its uid.
    Matched,
    /// This sender is not the registered instance, but a newer
    /// bridge is registered for its uid (anti-flap: the wire reply
    /// stays `true` so the stale sender cannot flap the live one).
    ReplacementRegistered,
    /// No bridge is registered for this sender's uid: the wire
    /// reply is `false`, the bridge's wedge signal to re-register.
    Unregistered,
}

impl PingReply {
    /// Whether the wire reply is `true` (matched or a replacement
    /// bridge is registered for the sender's uid).
    pub fn is_registered(self) -> bool {
        match self {
            PingReply::Matched | PingReply::ReplacementRegistered => true,
            PingReply::Unregistered => false,
        }
    }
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
        proxy: BridgeProxy<'static>,
    ) {
        if let Some(old_id) = self.by_uid.insert(uid, instance_id.clone()) {
            if let Some(replaced) = self.clients.remove(&old_id) {
                // Terminate the replaced instance's forwarding: its
                // loop exits silently (no synthesis), so events from
                // the stale bridge cannot re-seed tracking that the
                // BridgeRegistered handler just cleared.
                replaced.cancel_forwarding.cancel();
            }
            tracing::warn!(?uid, "replaced bridge instance");
        }
        if let Some(replaced) = self.clients.insert(
            instance_id.clone(),
            BridgeClient {
                uid,
                proxy,
                last_ping_millis: chrono::Utc::now().timestamp_millis(),
                cancel_forwarding: CancellationToken::new(),
            },
        ) {
            replaced.cancel_forwarding.cancel();
        }
        tracing::info!(?instance_id, ?uid, "bridge registered");
    }

    /// Whether a bridge is currently registered for `uid`.
    pub fn contains_uid(&self, uid: &Uid) -> bool {
        self.by_uid.contains_key(uid)
    }

    /// Record a `PingBridge` liveness stamp from `sender` (the
    /// caller's unique bus name, which is the instance id chosen at
    /// registration). Only the currently registered instance whose
    /// authenticated uid matches counts; returns that uid on a match,
    /// otherwise `None`. Liveness only: tracked-domain state lives in
    /// the enforcer and is never touched here.
    pub fn note_ping_by_sender(&mut self, sender: &str, uid: Uid, ping_millis: i64) -> Option<Uid> {
        let instance_id = PluginInstanceId::new(sender);
        let client = self.clients.get_mut(&instance_id)?;
        if client.uid != uid {
            return None;
        }
        client.last_ping_millis = ping_millis;
        Some(client.uid)
    }

    /// Note a `PingBridge` and classify its reply (see
    /// [`PingReply`]). Liveness only, as above.
    pub fn note_ping(&mut self, sender: &str, uid: Uid, ping_millis: i64) -> PingReply {
        if self.note_ping_by_sender(sender, uid, ping_millis).is_some() {
            return PingReply::Matched;
        }
        if self.contains_uid(&uid) {
            return PingReply::ReplacementRegistered;
        }
        PingReply::Unregistered
    }

    /// Last recorded ping (wall-clock millis) for `uid`'s registered
    /// bridge, if any.
    pub fn last_ping_millis_for_uid(&self, uid: Uid) -> Option<i64> {
        let instance_id = self.by_uid.get(&uid)?;
        self.clients.get(instance_id).map(|c| c.last_ping_millis)
    }

    /// Remove a bridge registration; returns its uid when it was present.
    /// The uid mapping is removed only when it still points at this
    /// instance, so cleanup of a replaced instance cannot clobber the
    /// mapping of a newer bridge for the same uid.
    pub fn unregister(&mut self, instance_id: &PluginInstanceId) -> Option<Uid> {
        let client = self.clients.remove(instance_id)?;
        // Terminate this instance's forwarding silently (see
        // `forward_domain_events` exits): the caller that unregisters
        // via the tick already stopped accrual, and a stream-end
        // cleanup reaching here finds the loop already gone — either
        // way no post-unregister event may reach the enforcer.
        client.cancel_forwarding.cancel();
        if self.by_uid.get(&client.uid) == Some(instance_id) {
            self.by_uid.remove(&client.uid);
        }
        tracing::info!(?client.uid, "bridge unregistered");
        Some(client.uid)
    }

    /// Return all currently registered UIDs.
    pub fn registered_uids(&self) -> Vec<Uid> {
        self.by_uid.keys().copied().collect()
    }

    /// Instance currently mapped to `uid`, if any. Lets the tick
    /// generation-check a probe captured against an earlier instance
    /// without cloning its proxy.
    pub fn instance_for_uid(&self, uid: Uid) -> Option<PluginInstanceId> {
        self.by_uid.get(&uid).cloned()
    }

    /// Clone the [`BridgeProxy`] for a registered uid without
    /// holding the registry lock across the subsequent D-Bus call,
    /// together with the instance it belongs to so callers can
    /// generation-check the answer. Returns `None` if no bridge is
    /// registered for that uid.
    pub fn domain_proxy_for_uid(
        &self,
        uid: Uid,
    ) -> Option<(PluginInstanceId, BridgeProxy<'static>)> {
        let instance_id = self.by_uid.get(&uid)?;
        let client = self.clients.get(instance_id)?;
        Some((instance_id.clone(), client.proxy.clone()))
    }

    /// Subscribe to a bridge's `DomainEvent` signals, parsed into
    /// [`PlatformEvent`]s. When the stream ends (bridge gone) or the
    /// bridge's unique name disappears from the bus, a final
    /// `DomainUnfocus` is synthesized so the enforcer flushes usage.
    /// `registry_handle` lets the forwarding task fence owner-gone
    /// synthesis for instances a newer bridge has replaced.
    pub fn subscribe_domain_events(
        &self,
        instance_id: &PluginInstanceId,
        handle: &tokio::runtime::Handle,
        registry_handle: Arc<RwLock<BridgeRegistry>>,
        connection: zbus::Connection,
    ) -> Option<tokio::sync::mpsc::Receiver<PlatformEvent>> {
        let client = self.clients.get(instance_id)?;
        let proxy = client.proxy.clone();
        let cancel_forwarding = client.cancel_forwarding.clone();
        let uid = client.uid;
        let watched_name = instance_id.as_str().to_owned();
        let instance_id = instance_id.clone();
        let (tx, rx) = tokio::sync::mpsc::channel::<PlatformEvent>(256);
        handle.spawn(async move {
            let owner_result = match DBusFdoProxy::new(&connection).await {
                // Arg0 filter at the bus: only this bridge unique
                // name's owner changes reach the loop; the in-loop
                // classify on signal args stays as defense-in-depth.
                Ok(fdo) => {
                    fdo.receive_name_owner_changed_with_args(&[(0, watched_name.as_str())])
                        .await
                }
                Err(e) => Err(e),
            };
            forward_domain_events(
                proxy.receive_domain_event().await,
                owner_result,
                tx,
                uid,
                watched_name,
                registry_handle,
                instance_id,
                cancel_forwarding,
            )
            .await;
        });
        Some(rx)
    }
}

impl Default for BridgeRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether a `NameOwnerChanged` triple means the watched bridge unique
/// name disappeared: name and old owner are the watched name and the
/// new owner is empty. Pure mirror of the bridge crate's
/// `classify_owner_change` precedent, narrowed to the gone arm.
fn bridge_owner_gone(watched: &str, name: &str, old_owner: &str, new_owner: &str) -> bool {
    name == watched && old_owner == watched && new_owner.is_empty()
}

/// Whether `instance_id` is still the registry's current bridge for
/// `uid` (replacement fence for owner-gone synthesis).
async fn bridge_still_current(
    registry: &Arc<RwLock<BridgeRegistry>>,
    uid: Uid,
    instance_id: &PluginInstanceId,
) -> bool {
    registry.read().await.instance_for_uid(uid).as_ref() == Some(instance_id)
}

/// Forward one bridge's `DomainEvent` stream into the platform channel.
/// Exits (exactly-once synthesis is preserved — only the two `break`
/// paths fall through to the single post-loop send, and both synthesis
/// sends are token-checked: skipped when `cancel_forwarding` has fired,
/// so an instance unregistered in the race window never synthesizes):
/// - subscribe failure: send `DomainUnfocus` (unless cancelled above),
///   return — a bridge that cannot be subscribed still flushes any
///   tracked domain instead of accruing through a dead subscription;
/// - `cancel_forwarding` fired (registry unregister or replacement):
///   return WITHOUT sending — the unregistering side already stopped
///   accrual (tick arm) or stale-cleared tracking (re-registration),
///   so a synthesis would flush the successor, and later stream items
///   must not re-seed tracking for an unregistered bridge;
/// - owner gone, instance replaced: return WITHOUT sending
///   (replacement fence; the new bridge's tracked domain survives);
/// - domain stream end: break → post-loop `DomainUnfocus` synthesis
///   (token-checked, skipped if cancelled in the race window);
/// - owner gone, instance still current: break → post-loop synthesis
///   (token-checked, same guard).
///   tx then drops, ending the caller's forwarder (which runs the
///   guarded unregister cleanup exactly once).
#[allow(
    clippy::too_many_arguments,
    reason = "forwarding context is threaded explicitly; a config struct would hide the wiring"
)]
async fn forward_domain_events(
    stream_result: zbus::Result<DomainEventStream>,
    owner_result: zbus::Result<NameOwnerChangedStream>,
    tx: mpsc::Sender<PlatformEvent>,
    uid: Uid,
    watched_name: String,
    registry: Arc<RwLock<BridgeRegistry>>,
    instance_id: PluginInstanceId,
    cancel_forwarding: CancellationToken,
) {
    let mut stream = match stream_result {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(?uid, "failed to subscribe DomainEvent signal: {e}");
            if !cancel_forwarding.is_cancelled() {
                tx.send(PlatformEvent::DomainUnfocus { uid }).await.ok();
            }
            return;
        }
    };
    let mut owner_stream = match owner_result {
        Ok(s) => Some(s),
        Err(e) => {
            tracing::warn!(?uid, error = %e, "bridge owner-watch subscribe failed; stream-end only");
            None
        }
    };
    loop {
        tokio::select! {
            biased;
            _ = cancel_forwarding.cancelled() => return,
            maybe_signal = stream.next() => {
                match maybe_signal {
                    Some(signal) => match signal.args() {
                        Ok(args) => {
                            if let Some(event) = parse_domain_event(args.tag, &args.domain, args.tab_id, uid) {
                                tx.send(event).await.ok();
                            }
                        }
                        Err(e) => tracing::warn!(?uid, error = %e, "failed to deserialize DomainEvent args"),
                    },
                    None => break,
                }
            }
            maybe_owner = async {
                match owner_stream.as_mut() {
                    Some(s) => s.next().await,
                    None => std::future::pending().await,
                }
            } => {
                match maybe_owner {
                    Some(owner) => match owner.args() {
                        Ok(args) if bridge_owner_gone(&watched_name, &args.name, &args.old_owner, &args.new_owner) => {
                            if bridge_still_current(&registry, uid, &instance_id).await {
                                break;
                            }
                            return;
                        }
                        Ok(_) => {}
                        Err(e) => tracing::warn!(?uid, error = %e, "failed to deserialize NameOwnerChanged args"),
                    },
                    None => owner_stream = None,
                }
            }
        }
    }
    if !cancel_forwarding.is_cancelled() {
        tx.send(PlatformEvent::DomainUnfocus { uid }).await.ok();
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
    pub(crate) blocked_apps: BlockedAppsMap,
    pub(crate) blocked_domains: BlockedDomainsMap,
    pub(crate) policy_tx: mpsc::Sender<InternalEvent>,
    pub(crate) signal_tx: mpsc::Sender<DaemonSignal>,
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
            bridge_registry,
            event_tx,
            blocked_apps,
            blocked_domains,
            tokio_handle,
            policy_tx,
            signal_tx,
        } = config;
        Self {
            policy_repo,
            categorization_repo,
            reports_repo,
            registry,
            bridge_registry,
            event_tx,
            blocked_apps,
            blocked_domains,
            policy_tx,
            signal_tx,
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

    // Given by_uid points at a newer instance while clients still holds
    // the older one, When the older instance unregisters, Then the
    // newer uid mapping survives; unregistering the current instance
    // removes it.
    #[tokio::test]
    async fn unregister_stale_instance_keeps_newer_by_uid_mapping() {
        use crate::blocking::test_support::{bridge_proxy_at, spawn_private_bus};

        let Some(bus) = spawn_private_bus() else {
            eprintln!(
                "skipping unregister_stale_instance_keeps_newer_by_uid_mapping: dbus-daemon not available"
            );
            return;
        };
        let Some(proxy) = bridge_proxy_at(bus.address()).await else {
            eprintln!(
                "skipping unregister_stale_instance_keeps_newer_by_uid_mapping: cannot build bridge proxy"
            );
            return;
        };
        let uid = Uid(1000);
        let older = PluginInstanceId::new("bridge-old");
        let newer = PluginInstanceId::new("bridge-new");
        let mut registry = BridgeRegistry::new();
        registry.clients.insert(
            older.clone(),
            BridgeClient {
                uid,
                proxy: proxy.clone(),
                last_ping_millis: 0,
                cancel_forwarding: CancellationToken::new(),
            },
        );
        registry.by_uid.insert(uid, newer.clone());

        assert_eq!(registry.unregister(&older), Some(uid));
        assert!(registry.contains_uid(&uid));
        assert!(!registry.clients.contains_key(&older));

        registry.clients.insert(
            newer.clone(),
            BridgeClient {
                uid,
                proxy,
                last_ping_millis: 0,
                cancel_forwarding: CancellationToken::new(),
            },
        );
        assert_eq!(registry.unregister(&newer), Some(uid));
        assert!(!registry.contains_uid(&uid));
    }

    // Given a registered bridge, When a newer instance replaces it
    // for the same uid, Then the replaced instance's forwarding token
    // is cancelled and the successor's is not; unregistering the
    // successor cancels its token.
    #[tokio::test]
    async fn replace_and_unregister_cancel_only_the_removed_instances_token() {
        use crate::blocking::test_support::{bridge_proxy_at, spawn_private_bus};

        let Some(bus) = spawn_private_bus() else {
            eprintln!(
                "skipping replace_and_unregister_cancel_only_the_removed_instances_token: dbus-daemon not available"
            );
            return;
        };
        let Some(proxy) = bridge_proxy_at(bus.address()).await else {
            eprintln!(
                "skipping replace_and_unregister_cancel_only_the_removed_instances_token: cannot build bridge proxy"
            );
            return;
        };
        let uid = Uid(1000);
        let older = PluginInstanceId::new(":1.42");
        let newer = PluginInstanceId::new(":1.43");
        let mut registry = BridgeRegistry::new();
        registry.register(older.clone(), uid, proxy.clone());
        let older_token = registry.clients[&older].cancel_forwarding.clone();
        assert!(!older_token.is_cancelled());

        registry.register(newer.clone(), uid, proxy);
        let newer_token = registry.clients[&newer].cancel_forwarding.clone();
        assert!(
            older_token.is_cancelled(),
            "replaced instance forwarding must be terminated"
        );
        assert!(
            !newer_token.is_cancelled(),
            "successor forwarding must survive replacement of its predecessor"
        );
        assert_eq!(registry.instance_for_uid(uid), Some(newer.clone()));

        assert_eq!(registry.unregister(&newer), Some(uid));
        assert!(
            newer_token.is_cancelled(),
            "unregistered instance forwarding must be terminated"
        );
        assert!(!registry.contains_uid(&uid));
    }

    // Given a registered bridge instance ":1.42" for uid 1000, When a
    // ping is noted by sender, Then only the matching sender+uid pair
    // stamps liveness; unknown senders and mismatched uids are no-ops.
    #[tokio::test]
    async fn note_ping_by_sender_stamps_only_matching_instance_for_uid() {
        use crate::blocking::test_support::{bridge_proxy_at, spawn_private_bus};

        let Some(bus) = spawn_private_bus() else {
            eprintln!(
                "skipping note_ping_by_sender_stamps_only_matching_instance_for_uid: dbus-daemon not available"
            );
            return;
        };
        let Some(proxy) = bridge_proxy_at(bus.address()).await else {
            eprintln!(
                "skipping note_ping_by_sender_stamps_only_matching_instance_for_uid: cannot build bridge proxy"
            );
            return;
        };
        let mut registry = BridgeRegistry::new();
        let instance = PluginInstanceId::new(":1.42");
        registry.clients.insert(
            instance.clone(),
            BridgeClient {
                uid: Uid(1000),
                proxy,
                last_ping_millis: 0,
                cancel_forwarding: CancellationToken::new(),
            },
        );
        registry.by_uid.insert(Uid(1000), instance);

        assert_eq!(
            registry.note_ping_by_sender(":1.42", Uid(1000), 111),
            Some(Uid(1000))
        );
        assert_eq!(registry.last_ping_millis_for_uid(Uid(1000)), Some(111));

        assert_eq!(registry.note_ping_by_sender(":1.99", Uid(1000), 222), None);
        assert_eq!(registry.note_ping_by_sender(":1.42", Uid(1001), 222), None);
        assert_eq!(
            registry.last_ping_millis_for_uid(Uid(1000)),
            Some(111),
            "rejected pings must not move liveness"
        );

        // Given the same registry, When the ping reply is computed,
        // Then a matched sender replies Matched and stamps liveness.
        let reply = registry.note_ping(":1.42", Uid(1000), 333);
        assert_eq!(reply, PingReply::Matched);
        assert!(reply.is_registered());
        assert_eq!(registry.last_ping_millis_for_uid(Uid(1000)), Some(333));

        // Given an unknown sender whose uid has a registered
        // (replacement) bridge, When the ping reply is computed,
        // Then it replies ReplacementRegistered (wire true) without
        // moving the stamp.
        let reply = registry.note_ping(":1.99", Uid(1000), 444);
        assert_eq!(reply, PingReply::ReplacementRegistered);
        assert!(reply.is_registered());
        assert_eq!(
            registry.last_ping_millis_for_uid(Uid(1000)),
            Some(333),
            "replacement-uid reply must not stamp the unknown sender"
        );

        // Given an unknown sender whose uid has no registered
        // bridge, When the ping reply is computed, Then it replies
        // Unregistered (wire false, the wedge signal).
        let reply = registry.note_ping(":1.99", Uid(1001), 444);
        assert_eq!(reply, PingReply::Unregistered);
        assert!(!reply.is_registered());
        assert_eq!(
            registry.note_ping(":1.42", Uid(1001), 444),
            PingReply::Unregistered
        );
    }

    // Given a DomainEvent subscription that fails to establish, When
    // forwarding runs, Then the first event is a synthesized
    // DomainUnfocus for the bridge uid.
    #[tokio::test]
    async fn subscribe_failure_synthesizes_domain_unfocus() {
        let (tx, mut rx) = mpsc::channel(1);
        forward_domain_events(
            Err(zbus::Error::Failure("subscribe failed".into())),
            Err(zbus::Error::Failure("owner watch failed".into())),
            tx,
            Uid(1000),
            ":1.42".to_owned(),
            Arc::new(RwLock::new(BridgeRegistry::new())),
            PluginInstanceId::new(":1.42"),
            CancellationToken::new(),
        )
        .await;
        assert!(matches!(
            rx.recv().await,
            Some(PlatformEvent::DomainUnfocus { uid: Uid(1000) })
        ));
    }

    // Given the watched bridge unique name with old owner set and new
    // owner empty, When classified, Then the bridge is gone.
    #[test]
    fn bridge_owner_gone_match_and_gone_fires() {
        assert!(bridge_owner_gone(":1.42", ":1.42", ":1.42", ""));
    }

    // Given a different name, a replacement owner, or a different old
    // owner, When classified, Then the watched bridge is not gone.
    #[test]
    fn bridge_owner_gone_other_shapes_do_not_fire() {
        assert!(!bridge_owner_gone(":1.42", ":1.99", ":1.99", ""));
        assert!(!bridge_owner_gone(":1.42", ":1.42", ":1.42", ":1.43"));
        assert!(!bridge_owner_gone(":1.42", ":1.42", "", ":1.42"));
        assert!(!bridge_owner_gone(":1.42", ":1.42", ":1.43", ""));
    }
}
