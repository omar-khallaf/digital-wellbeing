//! Browser-bridge D-Bus proxy (`org.wellbeing.v1.Bridge`).
//!
//! Mirrors the compositor-plugin `PluginManager` proxy: the daemon subscribes
//! to the bridge's `DomainEvent` signal and parses each payload into a
//! [`PlatformEvent`] for the enforcer's domain tracking.

use tracing::{debug, warn};
use wellbeing_core::{
    DomainPattern, Uid,
    dbus_constants::{DOMAIN_EVENT_TAG_BLOCK, DOMAIN_EVENT_TAG_FOCUS, DOMAIN_EVENT_TAG_UNFOCUS},
};
use zbus::proxy;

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
pub trait Bridge {
    #[zbus(signal)]
    fn domain_event(&self, tag: u32, domain: String, tab_id: u32) -> zbus::Result<()>;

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

/// Client wrapper for one bridge: asks it to display notifications
/// via `NotifyUser`; mirror of `PluginManagerClient`.
pub struct BridgeManagerClient {
    proxy: BridgeProxy<'static>,
}

impl BridgeManagerClient {
    pub fn new(_uid: Uid, proxy: BridgeProxy<'static>) -> Self {
        Self { proxy }
    }

    /// Ask the bridge to display a notification via its `NotifyUser`
    /// method. The error is returned (not swallowed) so the caller
    /// can tell delivery failed and skip its throttle record.
    pub async fn notify_user(&self, title: &str, body: &str) -> zbus::Result<()> {
        self.proxy.notify_user(title, body).await
    }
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
}
