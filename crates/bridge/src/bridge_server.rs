//! The `org.wellbeing.v1.Bridge` interface server plus the gated
//! `DomainEvent` emitter.
//!
//! One [`BridgeService`] is exported per bus connection before any
//! name interaction, so the daemon proxy works on whichever bus it
//! uses. Signals are emitted on the *selected* connection only, and
//! only once registration completed (`can_emit`, mirroring the
//! plugin's `canEmit()` gate).

use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use tokio::sync::mpsc;
use tracing::warn;
use wellbeing_core::dbus_constants::{
    BRIDGE_INTERFACE, BRIDGE_OBJECT_PATH, DOMAIN_EVENT_SIGNAL, DOMAIN_EVENT_TAG_FOCUS,
    DOMAIN_EVENT_TAG_UNFOCUS,
};
use zbus::Connection;
use zvariant::OwnedValue;

use crate::bus_resolution::BusKind;
use crate::daemon_client::SnapshotRequest;
use crate::domain::{FocusedDomain, TabId};
use crate::extension_msg::{DaemonStatusMessage, ExtensionMsg, parse_extension_message};
use crate::focused::SharedFocusedState;

/// Failure to build the probe reply payload.
#[derive(Debug, thiserror::Error)]
pub enum ProbePayloadError {
    #[error("probe payload serialization failed")]
    Serialize(#[source] zvariant::Error),
}

/// Build the `GetCurrentDomain` reply payload: a Variant wrapping the
/// `(usu)` struct — signature `v`, the only shape the daemon's
/// `OwnedValue` proxy accepts (bare `(usu)` fails its signature check).
pub fn variant_wrapped_payload(
    tag: u32,
    domain: &str,
    tab_id: u32,
) -> Result<OwnedValue, ProbePayloadError> {
    let structure = zvariant::Value::Structure(zvariant::Structure::from((tag, domain, tab_id)));
    OwnedValue::try_from(zvariant::Value::Value(Box::new(structure)))
        .map_err(ProbePayloadError::Serialize)
}

/// Freedesktop notifications proxy, used on the session connection
/// only (see `notify_user`).
#[zbus::proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    #[allow(
        clippy::too_many_arguments,
        reason = "freedesktop Notify wire argument list is fixed by the specification"
    )]
    async fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<String, zvariant::Value<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;
}

/// D-Bus interface object exported on every available bus connection.
pub struct BridgeService {
    focused: SharedFocusedState,
    /// Shared link state, for the session-bus connection notifications
    /// must go out on.
    link: Arc<LinkState>,
}

impl BridgeService {
    /// Serve probe answers from the shared foreground state;
    /// notifications go out on `link`'s session connection.
    pub fn new(focused: SharedFocusedState, link: Arc<LinkState>) -> Self {
        Self { focused, link }
    }
}

#[zbus::interface(name = "org.wellbeing.v1.Bridge")]
impl BridgeService {
    /// Current focused domain as a Variant-wrapped `(usu)` struct:
    /// focused ⇒ `(0, host, tab_id)`, none ⇒ `(1, "", 0)`.
    async fn get_current_domain(&self) -> Result<OwnedValue, zbus::fdo::Error> {
        let (tag, domain, tab_id) = self.focused.probe_payload();
        variant_wrapped_payload(tag, &domain, tab_id)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }

    /// Display a notification via the freedesktop notifications
    /// server on the session bus: the sandbox broker denies the
    /// system connection, and a flatpak session proxy restricts
    /// name ownership to the session bus.
    async fn notify_user(&self, title: String, body: String) -> Result<(), zbus::fdo::Error> {
        let Some(conn) = self.link.connection_for(BusKind::Session) else {
            return Err(zbus::fdo::Error::Failed(
                "no session bus connection for notification".to_string(),
            ));
        };
        // Built per call: notifications are throttled to at most
        // once a day per policy subject, so proxy construction cost
        // is irrelevant, and looking the connection up per call
        // honors whatever the link currently holds.
        let proxy = NotificationsProxy::new(&conn)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let _ = proxy
            .notify(
                "digital-wellbeing",
                0,
                "",
                &title,
                &body,
                &[],
                HashMap::new(),
                -1,
            )
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        Ok(())
    }
}

/// Result of one gated emission attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmitOutcome {
    /// The signal was handed to the selected connection.
    Emitted,
    /// Registration has not completed; the event was dropped.
    NotRegistered,
    /// No daemon bus is selected (degraded mode); dropped.
    NoDaemonBus,
    /// Resync found no focused domain, so nothing was re-emitted.
    NoCurrentFocus,
}

/// Shared link state: registration gate, selected daemon bus, and
/// both bus connections. One signal context exists per connection;
/// emission always goes through the selected connection's context.
pub struct LinkState {
    registered: AtomicBool,
    selected: Mutex<Option<BusKind>>,
    system: Mutex<Option<Connection>>,
    session: Mutex<Option<Connection>>,
    /// Last `daemon_status` value handed to the extension port.
    /// Starts at `None` so the first notify always sends the initial
    /// status on a fresh port, even when it is `false`.
    sent_daemon_status: Mutex<Option<bool>>,
    /// Sender to the live forwarder task's snapshot-request channel,
    /// replaced on every subscription spawn (bus switch installs a
    /// fresh receiver; the old forwarder is aborted). `None` when no
    /// forwarder exists.
    snapshot_sender: Mutex<Option<mpsc::Sender<SnapshotRequest>>>,
}

impl LinkState {
    /// Fresh state: unregistered, no bus selected, nothing opened.
    pub fn new() -> Self {
        Self {
            registered: AtomicBool::new(false),
            selected: Mutex::new(None),
            system: Mutex::new(None),
            session: Mutex::new(None),
            sent_daemon_status: Mutex::new(None),
            snapshot_sender: Mutex::new(None),
        }
    }

    /// Install the snapshot-request sender of the forwarder just
    /// spawned for the selected connection.
    pub fn set_snapshot_sender(&self, sender: Option<mpsc::Sender<SnapshotRequest>>) {
        *self
            .snapshot_sender
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = sender;
    }

    /// Ask the live forwarder to fetch a fresh snapshot. Never blocks:
    /// a full channel means a fetch is already pending or queued, so
    /// the request coalesces into it. Returns false when no forwarder
    /// is installed or its receiver is gone.
    pub fn request_snapshot(&self) -> bool {
        let sender = self
            .snapshot_sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(sender) = sender else {
            return false;
        };
        match sender.try_send(SnapshotRequest::Fetch) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => true,
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.set_snapshot_sender(None);
                false
            }
        }
    }

    /// Record the opened system-bus connection.
    pub fn set_system_connection(&self, conn: Option<Connection>) {
        *self.system.lock().unwrap_or_else(|e| e.into_inner()) = conn;
    }

    /// Record the opened session-bus connection.
    pub fn set_session_connection(&self, conn: Option<Connection>) {
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = conn;
    }

    /// The connection for `kind`, cloned out of the lock.
    pub fn connection_for(&self, kind: BusKind) -> Option<Connection> {
        let slot = match kind {
            BusKind::System => &self.system,
            BusKind::Session => &self.session,
        };
        slot.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The currently selected daemon bus, if any.
    pub fn selected(&self) -> Option<BusKind> {
        *self.selected.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Point emission and registration at `kind`'s bus.
    pub fn set_selected(&self, kind: Option<BusKind>) {
        *self.selected.lock().unwrap_or_else(|e| e.into_inner()) = kind;
    }

    /// Whether registration completed successfully.
    pub fn is_registered(&self) -> bool {
        self.registered.load(Ordering::SeqCst)
    }

    /// Set the registration gate (cleared when the daemon disappears).
    pub fn set_registered(&self, value: bool) {
        self.registered.store(value, Ordering::SeqCst);
    }

    /// Emit gate: registered and a daemon bus selected.
    pub fn can_emit(&self) -> bool {
        self.is_registered() && self.selected().is_some()
    }

    /// Report the current emit gate to the extension port, deduped
    /// against the last value sent: call after every registration or
    /// selection transition; unchanged values send nothing. A closed
    /// outbound queue means the browser is gone, so the send error is
    /// ignored; a full queue leaves the value unsent for the next call.
    pub fn notify_daemon_status(&self, outbound: &mpsc::Sender<String>) {
        // Sample the gate under the dedupe lock so concurrent notify
        // calls (both watcher tasks plus `run`) cannot send a stale
        // value after a fresher one; lock order here is
        // sent_daemon_status → selected, taken nowhere else in reverse.
        let mut last = self
            .sent_daemon_status
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let connected = self.can_emit();
        if *last == Some(connected) {
            return;
        }
        let frame = match DaemonStatusMessage::new(connected).to_json() {
            Ok(frame) => frame,
            Err(e) => {
                warn!(error = %e, connected, "daemon_status serialization failed; not sent");
                return;
            }
        };
        match outbound.try_send(frame) {
            Ok(()) => *last = Some(connected),
            Err(mpsc::error::TrySendError::Closed(_)) => *last = Some(connected),
            Err(mpsc::error::TrySendError::Full(_)) => {
                warn!(connected, "daemon_status queue full; not sent");
            }
        }
    }

    async fn emit_payload(&self, tag: u32, domain: &str, tab_id: u32) -> EmitOutcome {
        if !self.is_registered() {
            warn!(tag, domain, tab_id, "DomainEvent dropped: not registered");
            return EmitOutcome::NotRegistered;
        }
        let Some(kind) = self.selected() else {
            warn!(tag, domain, tab_id, "DomainEvent dropped: no daemon bus");
            return EmitOutcome::NoDaemonBus;
        };
        let Some(conn) = self.connection_for(kind) else {
            warn!(
                tag,
                domain, tab_id, "DomainEvent dropped: selected bus unopened"
            );
            return EmitOutcome::NoDaemonBus;
        };
        match conn
            .emit_signal(
                None::<&str>,
                BRIDGE_OBJECT_PATH,
                BRIDGE_INTERFACE,
                DOMAIN_EVENT_SIGNAL,
                &(tag, domain.to_owned(), tab_id),
            )
            .await
        {
            Ok(()) => EmitOutcome::Emitted,
            Err(e) => {
                warn!(tag, domain, tab_id, error = %e, "DomainEvent emit failed");
                EmitOutcome::NoDaemonBus
            }
        }
    }

    /// Emit a Focus signal (tag 0) for a freshly reported foreground tab.
    pub async fn emit_focus(&self, focused: &FocusedDomain) -> EmitOutcome {
        self.emit_payload(
            DOMAIN_EVENT_TAG_FOCUS,
            focused.host().as_str(),
            focused.tab().get(),
        )
        .await
    }

    /// Emit an Unfocus signal (tag 1): empty domain, tab of the cleared tab.
    pub async fn emit_unfocus(&self, cleared_tab: TabId) -> EmitOutcome {
        self.emit_payload(DOMAIN_EVENT_TAG_UNFOCUS, "", cleared_tab.get())
            .await
    }

    /// Resync re-emit after a successful (re)registration: if a tab
    /// is focused, re-emit its Focus so the daemon's stale-clear
    /// (`BridgeRegistered`) is immediately reseeded.
    pub async fn resync_emit(&self, focused: &SharedFocusedState) -> EmitOutcome {
        match focused.current() {
            Some(current) => self.emit_focus(&current).await,
            None => EmitOutcome::NoCurrentFocus,
        }
    }
}

impl Default for LinkState {
    fn default() -> Self {
        Self::new()
    }
}

/// Translate one validated extension report: update the foreground
/// state, then emit the matching `DomainEvent` 1:1. Host-change
/// dedup is the extension's job (Q16); the bridge never reorders.
pub async fn apply_extension_message(
    text: &str,
    focused: &SharedFocusedState,
    link: &Arc<LinkState>,
) -> Result<EmitOutcome, crate::extension_msg::ExtensionMsgError> {
    match parse_extension_message(text)? {
        ExtensionMsg::Focus {
            domain,
            tab,
            window,
        } => {
            let domain = FocusedDomain::new(domain, tab, window);
            focused.on_focus(domain.clone());
            Ok(link.emit_focus(&domain).await)
        }
        ExtensionMsg::Unfocus { tab, window: _ } => {
            let cleared_tab = focused.cleared_tab(tab);
            Ok(link.emit_unfocus(cleared_tab).await)
        }
        ExtensionMsg::SyncRequest => {
            if !link.is_registered() {
                Ok(EmitOutcome::NotRegistered)
            } else if link.selected().is_none() {
                Ok(EmitOutcome::NoDaemonBus)
            } else if link.request_snapshot() {
                // Queued, or coalesced into an already pending fetch.
                Ok(EmitOutcome::Emitted)
            } else {
                Ok(EmitOutcome::NoDaemonBus)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{TabId, WindowId};
    use wellbeing_core::DomainPattern;
    use zvariant::DynamicType;

    fn payload_fields(value: &OwnedValue) -> (u32, String, u32) {
        let owned = value.clone();
        let inner: zvariant::Value<'_> = owned.into();
        let boxed = match inner {
            zvariant::Value::Value(v) => *v,
            other => panic!("expected outer Variant, got {other:?}"),
        };
        let fields = match &boxed {
            zvariant::Value::Structure(s) => s.fields().to_vec(),
            other => panic!("expected inner struct, got {other:?}"),
        };
        let tag = match &fields[0] {
            zvariant::Value::U32(v) => *v,
            other => panic!("expected u32 tag, got {other:?}"),
        };
        let domain = match &fields[1] {
            zvariant::Value::Str(s) => s.to_string(),
            other => panic!("expected string domain, got {other:?}"),
        };
        let tab_id = match &fields[2] {
            zvariant::Value::U32(v) => *v,
            other => panic!("expected u32 tab id, got {other:?}"),
        };
        (tag, domain, tab_id)
    }

    #[test]
    fn focused_probe_payload_is_variant_wrapped_focus() {
        // Given a focused tag/host/tab triple.
        let value = variant_wrapped_payload(0, "example.com", 7).expect("focus payload");

        // Then the reply is the Variant-of-struct the daemon accepts.
        assert_eq!(payload_fields(&value), (0, "example.com".to_owned(), 7));
        assert_eq!(value.signature().to_string(), "v");
    }

    #[test]
    fn unfocused_probe_payload_is_variant_wrapped_unfocus_empty() {
        // Given the unfocus-empty triple.
        let value = variant_wrapped_payload(1, "", 0).expect("unfocus payload");

        // Then it decodes as tag 1 with empty domain and tab 0.
        assert_eq!(payload_fields(&value), (1, String::new(), 0));
        assert_eq!(value.signature().to_string(), "v");
    }

    #[test]
    fn link_state_gates_emission_until_registered_and_selected() {
        // Given a fresh link with neither gate satisfied.
        let link = LinkState::new();
        assert!(!link.can_emit());
        assert!(!link.is_registered());
        assert_eq!(link.selected(), None);

        // When both gates are set, emission is allowed.
        link.set_selected(Some(BusKind::Session));
        link.set_registered(true);
        assert!(link.can_emit());
    }

    #[test]
    fn notify_daemon_status_sends_only_on_change() {
        // Given a fresh link: emit gate closed, no status sent yet.
        let link = LinkState::new();
        let (outbound, mut frames) = mpsc::channel(4);

        // When notify runs on the fresh link, Then the initial false
        // status is sent (each port learns the baseline).
        link.notify_daemon_status(&outbound);
        assert_eq!(
            frames
                .try_recv()
                .expect("initial false daemon_status frame"),
            r#"{"type":"daemon_status","connected":false}"#
        );

        // When notify repeats with no transition, Then nothing is sent.
        link.notify_daemon_status(&outbound);
        assert!(frames.try_recv().is_err());

        // When registration completes, Then one true frame is sent.
        link.set_registered(true);
        link.set_selected(Some(BusKind::Session));
        link.notify_daemon_status(&outbound);
        assert_eq!(
            frames.try_recv().expect("true daemon_status frame"),
            r#"{"type":"daemon_status","connected":true}"#
        );

        // When notify repeats with no transition, Then nothing is sent.
        link.notify_daemon_status(&outbound);
        assert!(frames.try_recv().is_err());

        // When the gate closes again, Then one false frame is sent.
        link.set_registered(false);
        link.notify_daemon_status(&outbound);
        assert_eq!(
            frames.try_recv().expect("false daemon_status frame"),
            r#"{"type":"daemon_status","connected":false}"#
        );
    }

    #[test]
    fn request_snapshot_coalesces_when_channel_full() {
        // Given a capacity-1 snapshot channel already holding a fetch.
        let link = LinkState::new();
        let (sender, mut requests) = mpsc::channel(1);
        link.set_snapshot_sender(Some(sender));
        assert!(link.request_snapshot());

        // When another request arrives, Then it coalesces (true) and
        // still exactly one fetch is queued.
        assert!(link.request_snapshot());
        assert_eq!(
            requests.try_recv().expect("queued fetch"),
            SnapshotRequest::Fetch
        );
        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn request_snapshot_without_forwarder_is_false() {
        // Given no forwarder installed.
        let link = LinkState::new();

        // When a snapshot is requested, Then it reports no forwarder.
        assert!(!link.request_snapshot());
    }

    #[tokio::test]
    async fn sync_request_queues_fetch_when_registered() {
        // Given a registered, selected link with a live forwarder.
        let link = Arc::new(LinkState::new());
        link.set_selected(Some(BusKind::Session));
        link.set_registered(true);
        let (sender, mut requests) = mpsc::channel(1);
        link.set_snapshot_sender(Some(sender));
        let focused = SharedFocusedState::new();

        // When the extension asks for a sync, Then a fetch is queued.
        let outcome = apply_extension_message(r#"{"type":"sync_request"}"#, &focused, &link)
            .await
            .expect("sync_request parses");
        assert_eq!(outcome, EmitOutcome::Emitted);
        assert_eq!(
            requests.try_recv().expect("queued fetch"),
            SnapshotRequest::Fetch
        );
    }

    #[tokio::test]
    async fn sync_request_without_registration_is_gated() {
        // Given an unregistered link.
        let link = Arc::new(LinkState::new());
        let focused = SharedFocusedState::new();

        // When the extension asks for a sync, Then it is gated off.
        let outcome = apply_extension_message(r#"{"type":"sync_request"}"#, &focused, &link)
            .await
            .expect("sync_request parses");
        assert_eq!(outcome, EmitOutcome::NotRegistered);
    }

    #[tokio::test]
    async fn sync_request_without_bus_or_forwarder_is_no_daemon_bus() {
        // Given a registered link with no bus selected, then one
        // selected but with no live forwarder.
        let focused = SharedFocusedState::new();
        let link = Arc::new(LinkState::new());
        link.set_registered(true);

        // When sync is requested, Then each gap reports NoDaemonBus.
        let outcome = apply_extension_message(r#"{"type":"sync_request"}"#, &focused, &link)
            .await
            .expect("sync_request parses");
        assert_eq!(outcome, EmitOutcome::NoDaemonBus);

        link.set_selected(Some(BusKind::Session));
        let outcome = apply_extension_message(r#"{"type":"sync_request"}"#, &focused, &link)
            .await
            .expect("sync_request parses");
        assert_eq!(outcome, EmitOutcome::NoDaemonBus);
    }

    #[tokio::test]
    async fn emit_before_registration_is_dropped_without_bus() {
        // Given an unregistered link with a selected bus kind.
        let link = Arc::new(LinkState::new());
        link.set_selected(Some(BusKind::Session));
        let focused = FocusedDomain::new(
            DomainPattern::new("example.com").expect("valid domain"),
            TabId::new(7),
            WindowId::new(1),
        );

        // When a focus is emitted, Then it is gated off, not sent.
        assert_eq!(link.emit_focus(&focused).await, EmitOutcome::NotRegistered);
    }

    #[tokio::test]
    async fn resync_without_focus_emits_nothing() {
        // Given a registered, selected link and no focused domain.
        let link = Arc::new(LinkState::new());
        link.set_selected(Some(BusKind::Session));
        link.set_registered(true);
        let focused = SharedFocusedState::new();

        // When resync runs, Then there is nothing to re-emit.
        assert_eq!(
            link.resync_emit(&focused).await,
            EmitOutcome::NoCurrentFocus
        );
    }

    /// One recorded `org.freedesktop.Notifications.Notify` call.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RecordedNotify {
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints_empty: bool,
        expire_timeout: i32,
    }

    /// Fake freedesktop notifications server recording every call.
    struct FakeNotifications {
        calls: Arc<std::sync::Mutex<Vec<RecordedNotify>>>,
    }

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl FakeNotifications {
        #[allow(
            clippy::too_many_arguments,
            reason = "freedesktop Notify wire argument list is fixed by the specification"
        )]
        async fn notify(
            &self,
            app_name: String,
            replaces_id: u32,
            app_icon: String,
            summary: String,
            body: String,
            actions: Vec<String>,
            hints: HashMap<String, zvariant::OwnedValue>,
            expire_timeout: i32,
        ) -> u32 {
            self.calls
                .lock()
                .expect("notify recorder")
                .push(RecordedNotify {
                    app_name,
                    replaces_id,
                    app_icon,
                    summary,
                    body,
                    actions,
                    hints_empty: hints.is_empty(),
                    expire_timeout,
                });
            7
        }
    }

    #[zbus::proxy(
        interface = "org.wellbeing.v1.Bridge",
        default_service = "org.wellbeing.v1.Bridge",
        default_path = "/org/wellbeing/Bridge"
    )]
    trait BridgeNotifyClient {
        fn notify_user(&self, title: &str, body: &str) -> zbus::Result<()>;
    }

    /// A spawned private bus daemon, killed on drop.
    struct NotifyBusGuard(std::process::Child);

    impl Drop for NotifyBusGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn_notify_private_bus() -> Option<(String, NotifyBusGuard)> {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--print-address=1", "--nofork"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut stdout = BufReader::new(child.stdout.take()?);
        let mut address = String::new();
        stdout.read_line(&mut address).ok()?;
        let address = address.trim().to_owned();
        if address.is_empty() {
            return None;
        }
        Some((address, NotifyBusGuard(child)))
    }

    async fn connect_notify_at(address: &str) -> Connection {
        zbus::connection::Builder::address(address)
            .expect("address builder")
            .build()
            .await
            .expect("connect to private bus")
    }

    /// `NotifyUser` on the Bridge interface must forward to
    /// `org.freedesktop.Notifications.Notify` on the session bus with
    /// the frozen argument shape.
    #[tokio::test]
    async fn notify_user_forwards_to_freedesktop_notifications_on_session_bus() {
        let Some((address, _bus)) = spawn_notify_private_bus() else {
            eprintln!(
                "skipping notify_user_forwards_to_freedesktop_notifications_on_session_bus: dbus-daemon not available"
            );
            return;
        };
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let notifications_conn = connect_notify_at(&address).await;
        notifications_conn
            .object_server()
            .at(
                "/org/freedesktop/Notifications",
                FakeNotifications {
                    calls: calls.clone(),
                },
            )
            .await
            .expect("serve fake notifications");
        notifications_conn
            .request_name("org.freedesktop.Notifications")
            .await
            .expect("own notifications name");

        let link = Arc::new(LinkState::new());
        let session_conn = connect_notify_at(&address).await;
        link.set_session_connection(Some(session_conn));
        let service_conn = connect_notify_at(&address).await;
        service_conn
            .object_server()
            .at(
                BRIDGE_OBJECT_PATH,
                BridgeService::new(SharedFocusedState::new(), link),
            )
            .await
            .expect("serve bridge service");
        service_conn
            .request_name(BRIDGE_INTERFACE)
            .await
            .expect("own bridge name");

        let client_conn = connect_notify_at(&address).await;
        let client = BridgeNotifyClientProxy::builder(&client_conn)
            .build()
            .await
            .expect("bridge notify client proxy");
        client
            .notify_user(
                "Usage limit reached",
                "example.com has exceeded its usage threshold.",
            )
            .await
            .expect("NotifyUser call");

        assert_eq!(
            calls.lock().expect("notify recorder").clone(),
            vec![RecordedNotify {
                app_name: "digital-wellbeing".to_string(),
                replaces_id: 0,
                app_icon: String::new(),
                summary: "Usage limit reached".to_string(),
                body: "example.com has exceeded its usage threshold.".to_string(),
                actions: Vec::new(),
                hints_empty: true,
                expire_timeout: -1,
            }]
        );
    }

    /// With no session connection in the link, `NotifyUser` fails as
    /// a D-Bus `Failed` error instead of panicking or silently
    /// succeeding, so the daemon records no throttle for it.
    #[tokio::test]
    async fn notify_user_without_session_connection_is_failed_error() {
        let service = BridgeService::new(SharedFocusedState::new(), Arc::new(LinkState::new()));

        let result = service
            .notify_user("title".to_string(), "body".to_string())
            .await;

        assert!(matches!(result, Err(zbus::fdo::Error::Failed(_))));
    }

    #[tokio::test]
    async fn invalid_extension_message_is_rejected_before_any_emit() {
        // Given a focus report with an invalid host.
        let link = Arc::new(LinkState::new());
        link.set_selected(Some(BusKind::Session));
        link.set_registered(true);
        let focused = SharedFocusedState::new();

        // When it is applied, Then parsing fails and state is untouched.
        let outcome = apply_extension_message(
            r#"{"type":"focus","domain":"bad/domain","tabId":7,"windowId":1}"#,
            &focused,
            &link,
        )
        .await;
        assert!(outcome.is_err());
        assert!(focused.current().is_none());
    }
}
