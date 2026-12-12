use std::collections::HashMap;
use std::sync::Arc;

use futures::StreamExt;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use tracing::{error, info, warn};

use crate::platform::{PlatformEvent, PowerEventKind};
use wellbeing_core::{
    PluginInstanceId, Uid,
    dbus_constants::{
        EVENT_FIELD_APP_ID, EVENT_FIELD_POWER_TAG, EVENT_FIELD_TAG, EVENT_FIELD_TITLE,
        EVENT_POWER_HIBERNATE, EVENT_POWER_SHUTDOWN, EVENT_POWER_SUSPEND, EVENT_STRUCT_FIELD_COUNT,
        EVENT_TAG_BLOCK, EVENT_TAG_FOCUS, EVENT_TAG_IDLE, EVENT_TAG_LOCKED, EVENT_TAG_LOGOUT,
        EVENT_TAG_POWER, EVENT_TAG_RESUME, EVENT_TAG_UNFOCUS,
    },
};
use zbus::proxy;
use zvariant::OwnedValue;

/// The `org.wellbeing.v1.Plugin` D-Bus interface exposed by the compositor plugin.
///
/// Signals:
///   - `Event(payload: OwnedValue)` — unified event carrying a `(ussu)` struct.
#[proxy(
    interface = "org.wellbeing.v1.Plugin",
    default_path = "/org/wellbeing/Plugin"
)]
pub trait PluginManager {
    /// Unified event signal — `payload` is a D-Bus struct with signature `(ussu)`:
    ///
    ///   field | type   | contents
    ///   ------+--------+-----------------------------------------------
    ///   0     | u32    | event tag (EVENT_TAG_FOCUS / _UNFOCUS / …)
    ///   1     | string | app_class (Focus, Block)
    ///   2     | string | title  (Focus, Block)
    ///   3     | u32    | power_tag  (PowerEvent: Suspend / Hibernate / Shutdown)
    #[zbus(signal)]
    fn event(&self, payload: OwnedValue) -> zbus::Result<()>;

    /// Method returning the current focus state in the same `(ussu)` struct
    /// format as the `Event` signal.  The client should use
    /// [`parse_event_payload`] to decode the value.
    fn get_focus_state(&self) -> zbus::Result<OwnedValue>;

    /// Ask the plugin to display a notification (`title`, `body`) to
    /// the user of this session. No return payload; failure to
    /// display is a D-Bus error reply.
    fn notify_user(&self, title: &str, body: &str) -> zbus::Result<()>;
}

/// `NameOwnerChanged` source for plugin-disconnect detection
/// (mirror of the bridge fdo proxy in `dbus::controller`). zbus
/// signal streams addressed to a unique name do not end when that
/// peer disconnects, so registration also watches the plugin
/// unique name's owner changes directly.
#[proxy(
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

pub struct PluginManagerClient {
    pub uid: Uid,
    proxy: PluginManagerProxy<'static>,
    /// Termination token for this instance's forwarding task,
    /// created at registration and fired when this entry is removed
    /// from the registry (unregister or replacement). Per-entry, so
    /// cancelling a replaced instance never touches its successor.
    cancel_forwarding: CancellationToken,
}

impl PluginManagerClient {
    pub fn new(uid: Uid, proxy: PluginManagerProxy<'static>) -> Self {
        Self {
            uid,
            proxy,
            cancel_forwarding: CancellationToken::new(),
        }
    }

    /// Query the plugin's current focus state via `GetFocusState` D-Bus method.
    /// Returns the parsed [`PlatformEvent`] — including `Unfocus` when
    /// no app window is focused (the plugin sends [`EVENT_TAG_UNFOCUS`]
    /// with the uid).
    pub async fn current_focus(&self) -> Option<PlatformEvent> {
        let val = self.proxy.get_focus_state().await;
        match val {
            Ok(v) => {
                let parsed = parse_event_payload(v, self.uid);
                if parsed.is_none() {
                    warn!(uid = ?self.uid, "PluginManagerClient::current_focus: D-Bus call succeeded but parse failed");
                }
                parsed
            }
            Err(e) => {
                warn!(uid = ?self.uid, error = %e, "PluginManagerClient::current_focus: D-Bus call failed");
                None
            }
        }
    }

    /// Ask the plugin to display a notification via its `NotifyUser`
    /// method. The error is returned (not swallowed) so the caller
    /// can tell delivery failed and skip its throttle record.
    pub async fn notify_user(&self, title: &str, body: &str) -> zbus::Result<()> {
        self.proxy.notify_user(title, body).await
    }
}

pub struct PluginRegistry {
    clients: HashMap<PluginInstanceId, PluginManagerClient>,
    by_uid: HashMap<Uid, PluginInstanceId>,
}

impl PluginRegistry {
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
        proxy: PluginManagerProxy<'static>,
    ) {
        if let Some(old_id) = self.by_uid.insert(uid, instance_id.clone()) {
            if let Some(replaced) = self.clients.remove(&old_id) {
                // Terminate the replaced instance's forwarding: its
                // loop exits silently (no synthesis). Events it
                // already queued still drain through its forwarder
                // (bounded, bridge-parity); nothing new is read
                // from the stale plugin after this point.
                replaced.cancel_forwarding.cancel();
            }
            warn!(?uid, "replaced plugin instance");
        }
        if let Some(replaced) = self
            .clients
            .insert(instance_id.clone(), PluginManagerClient::new(uid, proxy))
        {
            replaced.cancel_forwarding.cancel();
        }
        info!(?instance_id, ?uid, "plugin registered");
    }

    /// Whether a plugin is currently registered for `uid`.
    pub fn contains_uid(&self, uid: &Uid) -> bool {
        self.by_uid.contains_key(uid)
    }

    /// Remove a plugin registration; returns its uid when present.
    /// The uid mapping is removed only when it still points at this
    /// instance, so cleanup of a replaced instance cannot clobber
    /// the mapping of a newer plugin for the same uid.
    pub fn unregister(&mut self, instance_id: &PluginInstanceId) -> Option<Uid> {
        let client = self.clients.remove(instance_id)?;
        // Terminate this instance's forwarding silently: the
        // subscription loop reads nothing new after this. Events
        // already queued in its per-plugin channel still drain
        // through the forwarder before its cleanup runs
        // (bounded, bridge-parity semantics).
        client.cancel_forwarding.cancel();
        if self.by_uid.get(&client.uid) == Some(instance_id) {
            self.by_uid.remove(&client.uid);
        }
        info!(?client.uid, "plugin unregistered");
        Some(client.uid)
    }

    /// Return all currently registered UIDs.
    pub fn registered_uids(&self) -> Vec<Uid> {
        self.by_uid.keys().copied().collect()
    }

    /// Instance currently mapped to `uid`, if any. Lets the
    /// owner-watch fence synthesis for instances a newer plugin
    /// has replaced.
    pub fn instance_for_uid(&self, uid: Uid) -> Option<PluginInstanceId> {
        self.by_uid.get(&uid).cloned()
    }

    /// Clone the [`PluginManagerProxy`] for a registered uid without holding the
    /// registry lock across the subsequent D-Bus call.
    ///
    /// Returns `None` if no plugin is registered for that uid.
    pub fn focus_proxy_for_uid(&self, uid: Uid) -> Option<(Uid, PluginManagerProxy<'static>)> {
        let instance_id = self.by_uid.get(&uid)?;
        let client = self.clients.get(instance_id)?;
        Some((client.uid, client.proxy.clone()))
    }

    /// Remove a plugin registration by uid. Safe to call after detecting
    /// that the plugin's D-Bus connection is dead (e.g. `current_focus()`
    /// returned an error).
    pub fn unregister_by_uid(&mut self, uid: Uid) {
        if let Some(instance_id) = self.by_uid.remove(&uid) {
            if let Some(client) = self.clients.remove(&instance_id) {
                client.cancel_forwarding.cancel();
            }
            info!(?uid, "plugin unregistered (stale/disconnected)");
        }
    }

    /// Snapshot one registered client's subscription essentials
    /// (uid, proxy, forwarding-cancel token) under a short guard,
    /// so callers can drop the registry lock before awaiting match
    /// establishment in [`Self::subscribe_signals`].
    pub(crate) fn event_subscription(
        &self,
        instance_id: &PluginInstanceId,
    ) -> Option<(Uid, PluginManagerProxy<'static>, CancellationToken)> {
        let client = self.clients.get(instance_id)?;
        Some((
            client.uid,
            client.proxy.clone(),
            client.cancel_forwarding.clone(),
        ))
    }

    /// Subscribe to the unified `Event` signal for one plugin
    /// client snapshot. Returns a receiver that yields parsed
    /// [`PlatformEvent`]s.
    ///
    /// The `Event` match is established here (awaited) before this
    /// returns, so a caller that replies to `RegisterPlugin` only
    /// after awaiting this method can never lose the client's
    /// resync emit: the match is in place before the reply can
    /// trigger it. The spawned forwarding task owns the created
    /// stream and exits silently when `cancel_forwarding` fires
    /// (unregister or replacement). On subscribe failure the
    /// returned receiver is already closed, so the caller's
    /// forwarder cleanup runs immediately (the bridge's
    /// subscribe-failure synthesis parity: its cleanup claims
    /// the registration and synthesizes the unfocus).
    pub async fn subscribe_signals(
        handle: &tokio::runtime::Handle,
        proxy: PluginManagerProxy<'static>,
        uid: Uid,
        cancel_forwarding: CancellationToken,
    ) -> tokio::sync::mpsc::Receiver<PlatformEvent> {
        let (tx, rx) = tokio::sync::mpsc::channel::<PlatformEvent>(256);
        let mut event_stream = match proxy.receive_event().await {
            Ok(s) => s,
            Err(e) => {
                error!(?uid, error = %e, "failed to subscribe Event signal");
                return rx;
            }
        };

        handle.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancel_forwarding.cancelled() => return,
                    maybe_signal = event_stream.next() => {
                        match maybe_signal {
                            Some(signal) => match signal.args() {
                                Ok(args) => {
                                    match parse_event_payload(args.payload, uid) {
                                        Some(event) => {
                                            tx.send(event).await.ok();
                                        }
                                        None => {
                                            warn!(?uid, "subscribe_signals: failed to parse event payload from plugin");
                                        }
                                    }
                                }
                                Err(e) => {
                                    warn!(?uid, error = %e, "subscribe_signals: failed to deserialize signal args");
                                }
                            },
                            None => break,
                        }
                    }
                }
            }
        });

        rx
    }

    /// Establish the owner-watch match for one registered plugin
    /// instance and spawn the watch task owning it.
    ///
    /// The `NameOwnerChanged` match (arg0-filtered to the
    /// instance's unique name) is established before this returns,
    /// so callers must spawn the watch before triggering anything
    /// that could kill the plugin: a death between match
    /// establishment and the `RegisterPlugin` reply is queued by
    /// the bus, not lost. (The `Event` stream does not end on
    /// peer disconnect, so no later fallback can recover it.)
    ///
    /// On owner-gone the watch does NOT synthesize or unregister
    /// directly: it fences (`instance_for_uid(uid)` must still
    /// name this instance), cancels only this instance's
    /// forwarding token, and exits. The subscription task then
    /// exits silently, the caller's forwarder drains every
    /// already-queued event in order, and only then does its
    /// stream-end cleanup claim the guarded unregister and
    /// synthesize exactly one [`PlatformEvent::Unfocus`] — so
    /// the synthesis can never overtake a queued `Focus` and
    /// re-seed tracking for a dead plugin. A superseded instance
    /// (or one already unregistered) exits silently, as does the
    /// watch when its forwarding token fires for any other
    /// reason. Subscribe failure warns and returns without
    /// spawning: death detection then rests on the `Event`
    /// stream-end fallback in the caller.
    pub async fn spawn_owner_watch(
        handle: &tokio::runtime::Handle,
        registry: Arc<RwLock<PluginRegistry>>,
        connection: zbus::Connection,
        instance_id: PluginInstanceId,
        uid: Uid,
    ) {
        // Fence + token snapshot under a short guard, before any
        // awaited bus work: a watch for an instance that is no
        // longer (or not yet) current never establishes a match.
        let cancel_forwarding = {
            let reg = registry.read().await;
            if reg.instance_for_uid(uid).as_ref() == Some(&instance_id) {
                reg.clients
                    .get(&instance_id)
                    .map(|c| c.cancel_forwarding.clone())
            } else {
                None
            }
        };
        let Some(cancel_forwarding) = cancel_forwarding else {
            return;
        };
        let watched_name = instance_id.as_str().to_owned();
        // Arg0 filter at the bus: only this plugin unique name's
        // owner changes reach the loop; the in-loop classify on
        // signal args stays as defense-in-depth.
        let owner_result = match DBusFdoProxy::new(&connection).await {
            Ok(fdo) => {
                fdo.receive_name_owner_changed_with_args(&[(0, watched_name.as_str())])
                    .await
            }
            Err(e) => Err(e),
        };
        let mut owner_stream = match owner_result {
            Ok(s) => s,
            Err(e) => {
                warn!(?uid, error = %e, "plugin owner-watch subscribe failed; stream-end fallback only");
                return;
            }
        };
        handle.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancel_forwarding.cancelled() => return,
                    maybe_owner = owner_stream.next() => {
                        let Some(signal) = maybe_owner else { return };
                        let args = match signal.args() {
                            Ok(a) => a,
                            Err(e) => {
                                warn!(?uid, error = %e, "failed to deserialize NameOwnerChanged args");
                                continue;
                            }
                        };
                        if plugin_owner_gone(
                            &watched_name,
                            &args.name,
                            &args.old_owner,
                            &args.new_owner,
                        ) {
                            // Fence again at fire time: a successor
                            // registered since spawn makes this
                            // death irrelevant (its own watch owns
                            // the uid now). Cancel only this
                            // instance's token; the caller's
                            // forwarder cleanup claims+synthesizes
                            // after draining (see doc above).
                            let still_current = {
                                let reg = registry.read().await;
                                reg.instance_for_uid(uid).as_ref() == Some(&instance_id)
                            };
                            if still_current {
                                cancel_forwarding.cancel();
                            }
                            return;
                        }
                    }
                }
            }
        });
    }
}

impl Default for PluginRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether a `NameOwnerChanged` triple means the watched plugin
/// unique name disappeared: name and old owner are the watched
/// name and the new owner is empty. Pure mirror of the bridge
/// `bridge_owner_gone` classifier, narrowed to the gone arm.
fn plugin_owner_gone(watched: &str, name: &str, old_owner: &str, new_owner: &str) -> bool {
    name == watched && old_owner == watched && new_owner.is_empty()
}

/// Parse a unified `Event` signal / `GetFocusState` reply payload into a
/// [`PlatformEvent`].
///
/// The payload is a D-Bus struct with signature `(ussu)`:
///
///   [`EVENT_FIELD_TAG`]       = u32 tag  (EVENT_TAG_FOCUS / …)
///   [`EVENT_FIELD_APP_ID`]    = string app_class
///   [`EVENT_FIELD_TITLE`]     = string title
///   [`EVENT_FIELD_POWER_TAG`] = u32 power_tag
///
/// Returns `None` on malformed input (invalid tag, bad struct shape, or
/// empty `app_class` for Focus/Block which fails [`wellbeing_core::AppClass`]
/// validation).
pub fn parse_event_payload(val: OwnedValue, uid: Uid) -> Option<PlatformEvent> {
    use zvariant::Value;

    let v: Value = val.into();
    // Unwrap outer Variant wrapper (D-Bus VARIANT / sdbus::Variant wrapping).
    let v = match v {
        Value::Value(boxed) => *boxed,
        other => other,
    };
    let f = match &v {
        Value::Structure(s) if s.fields().len() >= EVENT_STRUCT_FIELD_COUNT => s.fields(),
        other => {
            warn!(
                ?uid,
                value_type = ?std::mem::discriminant(other),
                value_debug = ?other,
                "parse_event_payload: expected struct — got unexpected Value shape"
            );
            return None;
        }
    };

    match &f[EVENT_FIELD_TAG] {
        Value::U32(EVENT_TAG_FOCUS) => {
            let app_class_str = match &f[EVENT_FIELD_APP_ID] {
                Value::Str(s) => s.as_str(),
                other => {
                    warn!(?uid, tag = "Focus", field = "app_class", value_debug = ?other, "parse_event_payload: expected string for app_class");
                    return None;
                }
            };
            let title_str = match &f[EVENT_FIELD_TITLE] {
                Value::Str(s) => s.as_str(),
                other => {
                    warn!(?uid, tag = "Focus", field = "title", value_debug = ?other, "parse_event_payload: expected string for title");
                    return None;
                }
            };
            let aid = match wellbeing_core::AppClass::new(app_class_str) {
                Ok(a) => a,
                Err(e) => {
                    warn!(?uid, tag = "Focus", app_class = app_class_str, error = %e, "parse_event_payload: AppClass validation failed");
                    return None;
                }
            };
            Some(PlatformEvent::Focus {
                app_class: aid,
                title: wellbeing_core::WindowTitle::new(title_str),
                uid,
            })
        }
        Value::U32(EVENT_TAG_UNFOCUS) => Some(PlatformEvent::Unfocus { uid }),
        Value::U32(EVENT_TAG_BLOCK) => {
            let app_class_str = match &f[EVENT_FIELD_APP_ID] {
                Value::Str(s) => s.as_str(),
                other => {
                    warn!(?uid, tag = "Block", field = "app_class", value_debug = ?other, "parse_event_payload: expected string for app_class");
                    return None;
                }
            };
            let title_str = match &f[EVENT_FIELD_TITLE] {
                Value::Str(s) => s.as_str(),
                other => {
                    warn!(?uid, tag = "Block", field = "title", value_debug = ?other, "parse_event_payload: expected string for title");
                    return None;
                }
            };
            let aid = match wellbeing_core::AppClass::new(app_class_str) {
                Ok(a) => a,
                Err(e) => {
                    warn!(?uid, tag = "Block", app_class = app_class_str, error = %e, "parse_event_payload: AppClass validation failed");
                    return None;
                }
            };
            Some(PlatformEvent::Block {
                app_class: aid,
                title: wellbeing_core::WindowTitle::new(title_str),
                uid,
            })
        }
        Value::U32(EVENT_TAG_IDLE) => Some(PlatformEvent::Idle { uid }),
        Value::U32(EVENT_TAG_RESUME) => Some(PlatformEvent::Resume { uid }),
        Value::U32(EVENT_TAG_LOGOUT) => Some(PlatformEvent::LogOut { uid }),
        Value::U32(EVENT_TAG_LOCKED) => Some(PlatformEvent::Locked { uid }),
        Value::U32(EVENT_TAG_POWER) => {
            let kind = match &f[EVENT_FIELD_POWER_TAG] {
                Value::U32(EVENT_POWER_HIBERNATE) => PowerEventKind::Hibernate,
                Value::U32(EVENT_POWER_SHUTDOWN) => PowerEventKind::Shutdown,
                Value::U32(EVENT_POWER_SUSPEND) => PowerEventKind::Suspend,
                other => {
                    warn!(?uid, power_tag_debug = ?other, "parse_event_payload: expected known power tag (0=suspend,1=hibernate,2=shutdown)");
                    return None;
                }
            };
            Some(PlatformEvent::PowerEvent { kind, uid })
        }
        tag => {
            warn!(?uid, tag_debug = ?tag, "parse_event_payload: unknown event tag");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use wellbeing_core::dbus_constants::{PLUGIN_INTERFACE, PLUGIN_OBJECT_PATH};

    /// Fake plugin peer object: owning a connection is what the
    /// owner-watch tests need (the unique name disappears on drop).
    struct FakePluginPeer;

    #[zbus::interface(name = "org.wellbeing.v1.Plugin")]
    impl FakePluginPeer {
        async fn notify_user(&self, _title: String, _body: String) -> Result<(), zbus::fdo::Error> {
            Ok(())
        }
    }

    async fn connect_at(address: &str) -> Option<zbus::Connection> {
        zbus::connection::Builder::address(address)
            .ok()?
            .build()
            .await
            .ok()
    }

    async fn serve_fake_plugin_peer(
        address: &str,
        own_well_known_name: bool,
    ) -> Option<zbus::Connection> {
        let conn = connect_at(address).await?;
        conn.object_server()
            .at(PLUGIN_OBJECT_PATH, FakePluginPeer)
            .await
            .ok()?;
        if own_well_known_name {
            conn.request_name(PLUGIN_INTERFACE).await.ok()?;
        }
        Some(conn)
    }

    fn unique_name_of(conn: &zbus::Connection) -> Option<String> {
        conn.unique_name().map(|n| n.to_string())
    }

    // Given the watched plugin unique name with old owner set and
    // new owner empty, When classified, Then the plugin is gone.
    #[test]
    fn plugin_owner_gone_match_and_gone_fires() {
        assert!(plugin_owner_gone(":1.42", ":1.42", ":1.42", ""));
    }

    // Given a different name, a replacement owner, or a different
    // old owner, When classified, Then the watched plugin is not gone.
    #[test]
    fn plugin_owner_gone_other_shapes_do_not_fire() {
        assert!(!plugin_owner_gone(":1.42", ":1.99", ":1.99", ""));
        assert!(!plugin_owner_gone(":1.42", ":1.42", ":1.42", ":1.43"));
        assert!(!plugin_owner_gone(":1.42", ":1.42", "", ":1.42"));
        assert!(!plugin_owner_gone(":1.42", ":1.42", ":1.43", ""));
    }

    // Given by_uid points at a newer instance while clients still
    // holds the older one, When the older instance unregisters,
    // Then the newer uid mapping survives; unregistering the
    // current instance removes it.
    #[tokio::test]
    async fn unregister_stale_instance_keeps_newer_by_uid_mapping() {
        use crate::blocking::test_support::{plugin_proxy_at, spawn_private_bus};

        let Some(bus) = spawn_private_bus() else {
            eprintln!(
                "skipping unregister_stale_instance_keeps_newer_by_uid_mapping: dbus-daemon not available"
            );
            return;
        };
        let Some(proxy) = plugin_proxy_at(bus.address()).await else {
            eprintln!(
                "skipping unregister_stale_instance_keeps_newer_by_uid_mapping: cannot build plugin proxy"
            );
            return;
        };
        let uid = Uid(1000);
        let older = PluginInstanceId::new("plugin-old");
        let newer = PluginInstanceId::new("plugin-new");
        let mut registry = PluginRegistry::new();
        registry
            .clients
            .insert(older.clone(), PluginManagerClient::new(uid, proxy.clone()));
        registry.by_uid.insert(uid, newer.clone());

        assert_eq!(registry.unregister(&older), Some(uid));
        assert!(registry.contains_uid(&uid));
        assert_eq!(registry.instance_for_uid(uid), Some(newer.clone()));
        assert!(!registry.clients.contains_key(&older));

        registry
            .clients
            .insert(newer.clone(), PluginManagerClient::new(uid, proxy));
        assert_eq!(registry.unregister(&newer), Some(uid));
        assert!(!registry.contains_uid(&uid));
        assert_eq!(registry.instance_for_uid(uid), None);
    }

    // Given a registered plugin, When a newer instance replaces it
    // for the same uid, Then the replaced instance's forwarding
    // token is cancelled and the successor's is not; unregistering
    // the successor cancels its token.
    #[tokio::test]
    async fn replace_and_unregister_cancel_only_the_removed_instances_token() {
        use crate::blocking::test_support::{plugin_proxy_at, spawn_private_bus};

        let Some(bus) = spawn_private_bus() else {
            eprintln!(
                "skipping replace_and_unregister_cancel_only_the_removed_instances_token: dbus-daemon not available"
            );
            return;
        };
        let Some(proxy) = plugin_proxy_at(bus.address()).await else {
            eprintln!(
                "skipping replace_and_unregister_cancel_only_the_removed_instances_token: cannot build plugin proxy"
            );
            return;
        };
        let uid = Uid(1000);
        let older = PluginInstanceId::new(":1.42");
        let newer = PluginInstanceId::new(":1.43");
        let mut registry = PluginRegistry::new();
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

    /// Test-local mirror of the production forwarder wiring in
    /// `register_plugin` (which lives in a private `dbus` submodule
    /// this test module cannot import): drain the per-plugin
    /// channel into `event_tx` in order, then on stream end claim
    /// the fenced guarded unregister and synthesize exactly one
    /// `Unfocus` iff the claim succeeds.
    fn forward_drained_with_claim(
        handle: &tokio::runtime::Handle,
        mut rx: tokio::sync::mpsc::Receiver<PlatformEvent>,
        event_tx: tokio::sync::mpsc::Sender<PlatformEvent>,
        registry: Arc<RwLock<PluginRegistry>>,
        instance: PluginInstanceId,
        uid: Uid,
    ) {
        handle.spawn(async move {
            while let Some(event) = rx.recv().await {
                if event_tx.send(event).await.is_err() {
                    break;
                }
            }
            let claimed = {
                let mut reg = registry.write().await;
                reg.instance_for_uid(uid).as_ref() == Some(&instance)
                    && reg.unregister(&instance).is_some()
            };
            if claimed {
                event_tx.send(PlatformEvent::Unfocus { uid }).await.ok();
            }
        });
    }

    /// Production wiring order for one instance: owner-watch match
    /// first (awaited), then the `Event` subscription snapshot
    /// (short guard) and match, then the draining forwarder.
    async fn wire_plugin_instance(
        handle: &tokio::runtime::Handle,
        registry: Arc<RwLock<PluginRegistry>>,
        watch_conn: zbus::Connection,
        instance: PluginInstanceId,
        uid: Uid,
        event_tx: tokio::sync::mpsc::Sender<PlatformEvent>,
    ) {
        PluginRegistry::spawn_owner_watch(
            handle,
            registry.clone(),
            watch_conn,
            instance.clone(),
            uid,
        )
        .await;
        let snapshot = {
            let reg = registry.read().await;
            reg.event_subscription(&instance)
                .expect("just-registered instance must have a subscription snapshot")
        };
        let (sub_uid, proxy, cancel_forwarding) = snapshot;
        let rx = PluginRegistry::subscribe_signals(handle, proxy, sub_uid, cancel_forwarding).await;
        forward_drained_with_claim(handle, rx, event_tx, registry, instance, uid);
    }

    /// Collect every event until the channel closes (the forwarder
    /// is the sole sender and drops it on exit), bounded so a
    /// wedged task fails instead of hanging.
    async fn collect_until_closed(
        rx: &mut tokio::sync::mpsc::Receiver<PlatformEvent>,
    ) -> Vec<PlatformEvent> {
        let mut out = Vec::new();
        let collect = async {
            while let Some(event) = rx.recv().await {
                out.push(event);
            }
        };
        match tokio::time::timeout(Duration::from_secs(10), collect).await {
            Ok(()) => out,
            Err(_) => panic!("event channel did not close within bound; collected {out:?}"),
        }
    }

    // Given a fake plugin peer registered in a real PluginRegistry
    // with owner-watch + subscription + draining forwarder wired
    // as in production, When the peer connection drops, Then
    // exactly one Unfocus is synthesized (after any queued events)
    // and the registry no longer holds the uid.
    #[tokio::test]
    async fn plugin_disconnect_live_synthesizes_exactly_one_unfocus_and_unregisters() {
        use crate::blocking::test_support::{plugin_proxy_at, spawn_private_bus};

        let Some(bus) = spawn_private_bus() else {
            eprintln!(
                "skipping plugin_disconnect_live_synthesizes_exactly_one_unfocus_and_unregisters: dbus-daemon not available"
            );
            return;
        };
        let Some(peer) = serve_fake_plugin_peer(bus.address(), true).await else {
            eprintln!(
                "skipping plugin_disconnect_live_synthesizes_exactly_one_unfocus_and_unregisters: cannot serve fake plugin peer"
            );
            return;
        };
        let Some(watched) = unique_name_of(&peer) else {
            eprintln!(
                "skipping plugin_disconnect_live_synthesizes_exactly_one_unfocus_and_unregisters: peer has no unique name"
            );
            return;
        };
        let Some(proxy) = plugin_proxy_at(bus.address()).await else {
            eprintln!(
                "skipping plugin_disconnect_live_synthesizes_exactly_one_unfocus_and_unregisters: cannot build plugin proxy"
            );
            return;
        };
        let uid = Uid(1000);
        let instance = PluginInstanceId::new(&watched);
        let registry = Arc::new(RwLock::new(PluginRegistry::new()));
        registry
            .write()
            .await
            .register(instance.clone(), uid, proxy);
        let Some(watch_conn) = connect_at(bus.address()).await else {
            eprintln!(
                "skipping plugin_disconnect_live_synthesizes_exactly_one_unfocus_and_unregisters: cannot connect watch connection"
            );
            return;
        };
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<PlatformEvent>(256);
        // Awaited wiring: both matches are established before the
        // peer drops, so the death signal cannot be missed.
        wire_plugin_instance(
            &tokio::runtime::Handle::current(),
            registry.clone(),
            watch_conn,
            instance.clone(),
            uid,
            event_tx,
        )
        .await;

        peer.close().await.expect("close fake plugin peer");

        let events = collect_until_closed(&mut event_rx).await;
        assert_eq!(
            events.len(),
            1,
            "disconnect must synthesize exactly one event: {events:?}"
        );
        assert!(
            matches!(events[0], PlatformEvent::Unfocus { uid: event_uid } if event_uid == uid),
            "the synthesized event must be Unfocus for the uid: {events:?}"
        );

        let reg = registry.read().await;
        assert!(!reg.contains_uid(&uid));
        assert_eq!(reg.instance_for_uid(uid), None);
        assert!(reg.registered_uids().is_empty());
    }

    // Given plugin A wired as in production, When plugin B replaces
    // A for the same uid and then A disconnects, Then no Unfocus is
    // synthesized and B stays registered.
    #[tokio::test]
    async fn plugin_replacement_live_old_disconnect_does_not_synthesize() {
        use crate::blocking::test_support::{plugin_proxy_at, spawn_private_bus};

        let Some(bus) = spawn_private_bus() else {
            eprintln!(
                "skipping plugin_replacement_live_old_disconnect_does_not_synthesize: dbus-daemon not available"
            );
            return;
        };
        let Some(peer_a) = serve_fake_plugin_peer(bus.address(), true).await else {
            eprintln!(
                "skipping plugin_replacement_live_old_disconnect_does_not_synthesize: cannot serve fake plugin peer A"
            );
            return;
        };
        let Some(watched_a) = unique_name_of(&peer_a) else {
            eprintln!(
                "skipping plugin_replacement_live_old_disconnect_does_not_synthesize: peer A has no unique name"
            );
            return;
        };
        let Some(proxy_a) = plugin_proxy_at(bus.address()).await else {
            eprintln!(
                "skipping plugin_replacement_live_old_disconnect_does_not_synthesize: cannot build plugin proxy A"
            );
            return;
        };
        // The successor owns a fresh connection (new unique name);
        // it must not request the well-known name A still owns.
        let Some(peer_b) = serve_fake_plugin_peer(bus.address(), false).await else {
            eprintln!(
                "skipping plugin_replacement_live_old_disconnect_does_not_synthesize: cannot serve fake plugin peer B"
            );
            return;
        };
        let Some(watched_b) = unique_name_of(&peer_b) else {
            eprintln!(
                "skipping plugin_replacement_live_old_disconnect_does_not_synthesize: peer B has no unique name"
            );
            return;
        };
        let Some(proxy_b) = plugin_proxy_at(bus.address()).await else {
            eprintln!(
                "skipping plugin_replacement_live_old_disconnect_does_not_synthesize: cannot build plugin proxy B"
            );
            return;
        };
        let uid = Uid(1000);
        let instance_a = PluginInstanceId::new(&watched_a);
        let instance_b = PluginInstanceId::new(&watched_b);
        let registry = Arc::new(RwLock::new(PluginRegistry::new()));
        registry
            .write()
            .await
            .register(instance_a.clone(), uid, proxy_a);
        let Some(watch_conn) = connect_at(bus.address()).await else {
            eprintln!(
                "skipping plugin_replacement_live_old_disconnect_does_not_synthesize: cannot connect watch connection"
            );
            return;
        };
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<PlatformEvent>(256);
        wire_plugin_instance(
            &tokio::runtime::Handle::current(),
            registry.clone(),
            watch_conn,
            instance_a.clone(),
            uid,
            event_tx,
        )
        .await;

        // B replaces A, then A disconnects.
        registry
            .write()
            .await
            .register(instance_b.clone(), uid, proxy_b);
        assert_eq!(
            registry.read().await.instance_for_uid(uid),
            Some(instance_b.clone())
        );
        peer_a.close().await.expect("close fake plugin peer A");

        // Channel closure proves A's forwarder drained and its
        // cleanup fence ran: a synthesis would have arrived first.
        let events = collect_until_closed(&mut event_rx).await;
        assert!(
            events.is_empty(),
            "stale plugin disconnect must synthesize nothing: {events:?}"
        );

        let reg = registry.read().await;
        assert!(reg.contains_uid(&uid));
        assert_eq!(reg.instance_for_uid(uid), Some(instance_b));
        drop(reg);
        drop(peer_b);
    }
}
