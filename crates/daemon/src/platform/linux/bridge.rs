//! Browser-bridge D-Bus proxy (`org.wellbeing.v1.Bridge`).
//!
//! Mirrors the compositor-plugin `Manager` proxy: the daemon subscribes
//! to the bridge's `DomainEvent` signal and parses each payload into a
//! [`PlatformEvent`] for the enforcer's domain tracking.

use tracing::{debug, warn};
use wellbeing_core::{
    DomainPattern, Uid,
    dbus_constants::{
        DOMAIN_EVENT_FIELD_DOMAIN, DOMAIN_EVENT_FIELD_TAB_ID, DOMAIN_EVENT_FIELD_TAG,
        DOMAIN_EVENT_STRUCT_FIELD_COUNT, DOMAIN_EVENT_TAG_BLOCK, DOMAIN_EVENT_TAG_FOCUS,
        DOMAIN_EVENT_TAG_UNFOCUS,
    },
};
use zbus::proxy;
use zvariant::OwnedValue;

use crate::platform::PlatformEvent;

/// The `org.wellbeing.v1.Bridge` interface exposed by the browser bridge.
///
/// Signals:
///   - `DomainEvent(tag: u32, domain: s, tab_id: u32)` —
///     tag 0=Focus, 1=Unfocus, 2=Block.
#[proxy(
    interface = "org.wellbeing.v1.Bridge",
    default_path = "/org/wellbeing/Bridge"
)]
pub trait BridgeManager {
    #[zbus(signal)]
    fn domain_event(&self, tag: u32, domain: String, tab_id: u32) -> zbus::Result<()>;

    /// Method returning the current focused domain in the same `(usu)`
    /// struct format as the `DomainEvent` signal. The client should use
    /// [`parse_domain_event_payload`] to decode the value.
    fn get_current_domain(&self) -> zbus::Result<OwnedValue>;

    /// Ask the bridge to display a notification (`title`, `body`) to
    /// the user of this session. No return payload; failure to
    /// display is a D-Bus error reply.
    fn notify_user(&self, title: &str, body: &str) -> zbus::Result<()>;
}

/// Parse one `DomainEvent` payload into a [`PlatformEvent`].
///
/// Tag 2 (Block) is a daemon→bridge notice echoed back, so it is logged
/// and ignored here; invalid domains and unknown tags yield `None`.
pub fn parse_domain_event(tag: u32, domain: &str, tab_id: u32, uid: Uid) -> Option<PlatformEvent> {
    match tag {
        DOMAIN_EVENT_TAG_FOCUS => match DomainPattern::new(domain) {
            Ok(domain) => Some(PlatformEvent::DomainFocus { uid, domain }),
            Err(e) => {
                warn!(?uid, %domain, error = %e, "parse_domain_event: invalid domain");
                None
            }
        },
        DOMAIN_EVENT_TAG_UNFOCUS => Some(PlatformEvent::DomainUnfocus { uid }),
        DOMAIN_EVENT_TAG_BLOCK => {
            debug!(?uid, %domain, tab_id, "parse_domain_event: Block tag from bridge — ignoring");
            None
        }
        other => {
            warn!(
                ?uid,
                tag = other,
                "parse_domain_event: unknown domain event tag"
            );
            None
        }
    }
}

/// Three-state answer of a `GetCurrentDomain` probe. Unlike the plugin
/// path (where Unfocus is a normal parse result), the domain tick must
/// distinguish "no tab focused" from "bridge unreachable".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    Domain(DomainPattern),
    Unfocused,
    Unreachable,
}

/// Client wrapper for one bridge: queries its current domain via
/// `GetCurrentDomain` and asks it to display notifications via
/// `NotifyUser`; mirror of `ManagerClient`.
pub struct BridgeProbeClient {
    uid: Uid,
    proxy: BridgeManagerProxy<'static>,
}

impl BridgeProbeClient {
    pub fn new(uid: Uid, proxy: BridgeManagerProxy<'static>) -> Self {
        Self { uid, proxy }
    }

    pub async fn current_domain(&self) -> ProbeOutcome {
        let val = match self.proxy.get_current_domain().await {
            Ok(v) => v,
            Err(e) => {
                warn!(uid = ?self.uid, error = %e, "BridgeProbeClient::current_domain: D-Bus call failed");
                return ProbeOutcome::Unreachable;
            }
        };
        match parse_domain_event_payload(val, self.uid) {
            Some(PlatformEvent::DomainFocus { domain, .. }) => ProbeOutcome::Domain(domain),
            Some(PlatformEvent::DomainUnfocus { .. }) => ProbeOutcome::Unfocused,
            other => {
                warn!(uid = ?self.uid, event = ?other, "BridgeProbeClient::current_domain: unparsable probe reply");
                ProbeOutcome::Unreachable
            }
        }
    }

    /// Ask the bridge to display a notification via its `NotifyUser`
    /// method. The error is returned (not swallowed) so the caller
    /// can tell delivery failed and skip its throttle record.
    pub async fn notify_user(&self, title: &str, body: &str) -> zbus::Result<()> {
        self.proxy.notify_user(title, body).await
    }
}

fn payload_u32(fields: &[zvariant::Value<'_>], index: usize, name: &str, uid: Uid) -> Option<u32> {
    match &fields[index] {
        zvariant::Value::U32(v) => Some(*v),
        other => {
            warn!(?uid, field = name, value_debug = ?other, "parse_domain_event_payload: expected u32 field");
            None
        }
    }
}

fn payload_str<'a>(fields: &'a [zvariant::Value<'_>], index: usize, uid: Uid) -> Option<&'a str> {
    match &fields[index] {
        zvariant::Value::Str(s) => Some(s.as_str()),
        other => {
            warn!(?uid, field = "domain", value_debug = ?other, "parse_domain_event_payload: expected string field");
            None
        }
    }
}

/// Parse a `GetCurrentDomain` reply payload into a [`PlatformEvent`],
/// mirroring `parse_event_payload` for the plugin. The payload is a
/// `(usu)` struct, optionally wrapped in an outer Variant; tag
/// semantics are delegated to [`parse_domain_event`]. Malformed input
/// yields `None` with a warning.
pub fn parse_domain_event_payload(val: OwnedValue, uid: Uid) -> Option<PlatformEvent> {
    use zvariant::Value;
    let v: Value = val.into();
    let v = match v {
        Value::Value(boxed) => *boxed,
        other => other,
    };
    let fields = match &v {
        Value::Structure(s) if s.fields().len() >= DOMAIN_EVENT_STRUCT_FIELD_COUNT => s.fields(),
        other => {
            warn!(?uid, value_debug = ?other, "parse_domain_event_payload: expected struct — got unexpected Value shape");
            return None;
        }
    };
    let tag = payload_u32(fields, DOMAIN_EVENT_FIELD_TAG, "tag", uid)?;
    let domain = payload_str(fields, DOMAIN_EVENT_FIELD_DOMAIN, uid)?;
    let tab_id = payload_u32(fields, DOMAIN_EVENT_FIELD_TAB_ID, "tab_id", uid)?;
    parse_domain_event(tag, domain, tab_id, uid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_focus_normalizes_domain() {
        // Given a Focus tag with an unnormalized host.
        let event = parse_domain_event(0, "WWW.Example.COM", 7, Uid(1000));

        // Then it becomes DomainFocus carrying the normalized domain.
        match event {
            Some(PlatformEvent::DomainFocus { uid, domain }) => {
                assert_eq!(uid, Uid(1000));
                assert_eq!(domain.as_str(), "www.example.com");
            }
            other => panic!("expected DomainFocus, got {other:?}"),
        }
    }

    #[test]
    fn parse_invalid_domain_is_skipped() {
        // Given a Focus tag whose domain fails DomainPattern validation.
        assert!(parse_domain_event(0, "bad/domain", 7, Uid(1000)).is_none());
        assert!(parse_domain_event(0, "", 7, Uid(1000)).is_none());
    }

    #[test]
    fn parse_unfocus_ignores_domain_field() {
        // Given an Unfocus tag, Then uid alone drives the event.
        let event = parse_domain_event(1, "", 0, Uid(1000));
        assert!(matches!(
            event,
            Some(PlatformEvent::DomainUnfocus { uid: Uid(1000) })
        ));
    }

    #[test]
    fn parse_block_and_unknown_tags_are_ignored() {
        // Given Block (daemon-owned) and unknown tags, Then both are None.
        assert!(parse_domain_event(2, "example.com", 3, Uid(1000)).is_none());
        assert!(parse_domain_event(99, "example.com", 3, Uid(1000)).is_none());
    }

    fn domain_payload(tag: u32, domain: &str, tab_id: u32) -> OwnedValue {
        let value = zvariant::Value::Structure(zvariant::Structure::from((tag, domain, tab_id)));
        OwnedValue::try_from(value).expect("struct payload")
    }

    fn variant_domain_payload(tag: u32, domain: &str, tab_id: u32) -> OwnedValue {
        let inner = zvariant::Value::Structure(zvariant::Structure::from((tag, domain, tab_id)));
        OwnedValue::try_from(zvariant::Value::Value(Box::new(inner))).expect("variant payload")
    }

    #[test]
    fn parse_domain_event_payload_focus_and_unfocus() {
        // Given Focus payloads bare and Variant-wrapped, When parsed,
        // Then both decode like parse_domain_event.
        let bare = parse_domain_event_payload(domain_payload(0, "Example.COM", 7), Uid(1000));
        let wrapped =
            parse_domain_event_payload(variant_domain_payload(0, "Example.COM", 7), Uid(1000));
        match (bare, wrapped) {
            (
                Some(PlatformEvent::DomainFocus { uid: a, domain: d1 }),
                Some(PlatformEvent::DomainFocus { uid: b, domain: d2 }),
            ) => {
                assert_eq!(a, Uid(1000));
                assert_eq!(b, Uid(1000));
                assert_eq!(d1.as_str(), "example.com");
                assert_eq!(d2.as_str(), "example.com");
            }
            other => panic!("expected two DomainFocus events, got {other:?}"),
        }

        // Given an Unfocus payload, Then uid alone drives the event.
        let event = parse_domain_event_payload(domain_payload(1, "", 0), Uid(1000));
        assert!(matches!(
            event,
            Some(PlatformEvent::DomainUnfocus { uid: Uid(1000) })
        ));
    }

    #[test]
    fn parse_domain_event_payload_malformed_is_none() {
        // Given a bad tag, an invalid domain, a wrong shape, and a
        // wrong field type, When parsed, Then each yields None.
        assert!(
            parse_domain_event_payload(domain_payload(99, "example.com", 7), Uid(1000)).is_none()
        );
        assert!(
            parse_domain_event_payload(domain_payload(0, "bad/domain", 7), Uid(1000)).is_none()
        );
        let scalar = OwnedValue::try_from(zvariant::Value::U32(3)).expect("scalar payload");
        assert!(parse_domain_event_payload(scalar, Uid(1000)).is_none());
        let wrong = zvariant::Value::Structure(zvariant::Structure::from((0u32, 5u32, 7u32)));
        let wrong = OwnedValue::try_from(wrong).expect("wrong-type payload");
        assert!(parse_domain_event_payload(wrong, Uid(1000)).is_none());
    }
}
