//! The `org.wellbeing.v1.Bridge` interface server plus the gated
//! `DomainEvent` emitter.
//!
//! One [`BridgeService`] is exported per bus connection before any
//! name interaction, so the daemon proxy works on whichever bus it
//! uses. Signals are emitted on the *selected* connection only, and
//! only once registration completed (`can_emit`, mirroring the
//! plugin's `canEmit()` gate).

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use tracing::warn;
use wellbeing_core::dbus_constants::{
    BRIDGE_INTERFACE, BRIDGE_OBJECT_PATH, DOMAIN_EVENT_SIGNAL, DOMAIN_EVENT_TAG_FOCUS,
    DOMAIN_EVENT_TAG_UNFOCUS,
};
use zbus::Connection;
use zvariant::OwnedValue;

use crate::bus_resolution::BusKind;
use crate::domain::{FocusedDomain, TabId};
use crate::extension_msg::{ExtensionMsg, parse_extension_message};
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

/// D-Bus interface object exported on every available bus connection.
pub struct BridgeService {
    focused: SharedFocusedState,
}

impl BridgeService {
    /// Serve probe answers from the shared foreground state.
    pub fn new(focused: SharedFocusedState) -> Self {
        Self { focused }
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
}

impl LinkState {
    /// Fresh state: unregistered, no bus selected, nothing opened.
    pub fn new() -> Self {
        Self {
            registered: AtomicBool::new(false),
            selected: Mutex::new(None),
            system: Mutex::new(None),
            session: Mutex::new(None),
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
