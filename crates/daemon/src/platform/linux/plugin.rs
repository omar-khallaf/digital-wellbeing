use std::collections::HashMap;

use futures::StreamExt;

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

pub struct PluginManagerClient {
    pub uid: Uid,
    proxy: PluginManagerProxy<'static>,
    /// Wall-clock millis of the plugin's last `PingPlugin` (stamped
    /// at registration too: registering is itself a liveness proof,
    /// covering the ticks before the plugin's first periodic ping).
    /// The enforcer tick compares this against its clock, which is
    /// the system clock in production; a stamp ahead of the enforcer
    /// clock yields a negative age and is not trusted as fresh.
    last_ping_millis: i64,
}

impl PluginManagerClient {
    pub fn new(uid: Uid, proxy: PluginManagerProxy<'static>) -> Self {
        Self {
            uid,
            proxy,
            last_ping_millis: 0,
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
            self.clients.remove(&old_id);
            warn!(?uid, "replaced plugin instance");
        }
        let mut client = PluginManagerClient::new(uid, proxy);
        client.last_ping_millis = chrono::Utc::now().timestamp_millis();
        info!(?instance_id, ?uid, "plugin registered");
        self.clients.insert(instance_id, client);
    }

    /// Whether a plugin is currently registered for `uid`.
    pub fn contains_uid(&self, uid: &Uid) -> bool {
        self.by_uid.contains_key(uid)
    }

    /// Record a `PingPlugin` liveness stamp from `sender` (the
    /// caller's unique bus name, which is the instance id chosen at
    /// registration) and classify the wire reply. Only the
    /// currently registered instance whose authenticated uid
    /// matches stamps liveness; `true` iff matched or a plugin is
    /// registered for `uid` (a newer replacement — anti-flap, the
    /// stale sender must not learn `false` and flap the live one).
    /// Liveness only: tracked-focus state lives in the enforcer and
    /// is never touched here.
    pub fn note_ping(&mut self, sender: &str, uid: Uid, ping_millis: i64) -> bool {
        let instance_id = PluginInstanceId::new(sender);
        if let Some(client) = self.clients.get_mut(&instance_id)
            && client.uid == uid
        {
            client.last_ping_millis = ping_millis;
            return true;
        }
        self.contains_uid(&uid)
    }

    /// Last recorded ping (wall-clock millis) for `uid`'s registered
    /// plugin, if any.
    pub fn last_ping_millis_for_uid(&self, uid: Uid) -> Option<i64> {
        let instance_id = self.by_uid.get(&uid)?;
        self.clients.get(instance_id).map(|c| c.last_ping_millis)
    }

    pub fn unregister(&mut self, instance_id: &PluginInstanceId) {
        if let Some(client) = self.clients.remove(instance_id) {
            self.by_uid.remove(&client.uid);
            info!(?client.uid, "plugin unregistered");
        }
    }

    /// Return all currently registered UIDs.
    pub fn registered_uids(&self) -> Vec<Uid> {
        self.by_uid.keys().copied().collect()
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
            self.clients.remove(&instance_id);
            info!(?uid, "plugin unregistered (stale/disconnected)");
        }
    }

    /// Subscribe to the unified `Event` signal from a plugin instance.
    /// Returns a receiver that yields parsed [`PlatformEvent`]s.
    pub async fn subscribe_signals(
        &self,
        instance_id: &PluginInstanceId,
        handle: &tokio::runtime::Handle,
    ) -> Option<tokio::sync::mpsc::Receiver<PlatformEvent>> {
        let client = self.clients.get(instance_id)?;
        let proxy = client.proxy.clone();
        let uid = client.uid;
        let (tx, rx) = tokio::sync::mpsc::channel::<PlatformEvent>(256);

        handle.spawn(async move {
            let mut event_stream = match proxy.receive_event().await {
                Ok(s) => s,
                Err(e) => {
                    error!("failed to subscribe Event signal: {e}");
                    return;
                }
            };

            loop {
                tokio::select! {
                    Some(signal) = event_stream.next() => {
                        match signal.args() {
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
                        }
                    }
                    else => break,
                }
            }
        });

        Some(rx)
    }
}

impl Default for PluginRegistry {
    fn default() -> Self {
        Self::new()
    }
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
    use super::*;

    // Given a registered plugin instance ":1.42" for uid 1000, When a
    // ping is noted, Then only the matching sender+uid pair stamps
    // liveness and replies true; a sender whose uid has a registered
    // (replacement) plugin replies true without stamping; a sender
    // whose uid has no plugin replies false.
    #[tokio::test]
    async fn note_ping_stamps_only_matching_instance_and_classifies_reply() {
        use crate::blocking::test_support::{plugin_proxy_at, spawn_private_bus};

        let Some(bus) = spawn_private_bus() else {
            eprintln!(
                "skipping note_ping_stamps_only_matching_instance_and_classifies_reply: dbus-daemon not available"
            );
            return;
        };
        let Some(proxy) = plugin_proxy_at(bus.address()).await else {
            eprintln!(
                "skipping note_ping_stamps_only_matching_instance_and_classifies_reply: cannot build plugin proxy"
            );
            return;
        };
        let mut registry = PluginRegistry::new();
        registry.register(PluginInstanceId::new(":1.42"), Uid(1000), proxy);
        assert!(
            registry
                .last_ping_millis_for_uid(Uid(1000))
                .is_some_and(|stamp| stamp > 0),
            "register must stamp liveness"
        );

        assert!(registry.note_ping(":1.42", Uid(1000), 111));
        assert_eq!(registry.last_ping_millis_for_uid(Uid(1000)), Some(111));

        assert!(
            registry.note_ping(":1.99", Uid(1000), 222),
            "replacement-uid ping must reply true"
        );
        assert_eq!(
            registry.last_ping_millis_for_uid(Uid(1000)),
            Some(111),
            "replacement-uid ping must not stamp the unknown sender"
        );

        assert!(!registry.note_ping(":1.99", Uid(1001), 444));
        assert!(!registry.note_ping(":1.42", Uid(1001), 444));
        assert_eq!(registry.last_ping_millis_for_uid(Uid(1000)), Some(111));
        assert_eq!(registry.last_ping_millis_for_uid(Uid(1001)), None);
    }
}
