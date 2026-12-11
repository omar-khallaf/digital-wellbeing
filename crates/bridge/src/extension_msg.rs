//! Extension ↔ bridge JSON schema (Q15) and boundary validation.
//!
//! Inbound: `{"type":"focus","domain":…,"tabId":…,"windowId":…}` and
//! `{"type":"unfocus","tabId":…,"windowId":…}` (no domain).
//! Outbound: `{"type":"domain_blocked","domain":…,"blocked":bool,
//! "reason":<u8>}` and `{"type":"daemon_status","connected":bool}`.
//! Validation happens here, once; later code trusts the validated
//! [`ExtensionMsg`] values.

use serde::{Deserialize, Serialize};
use wellbeing_core::{BlockReason, DomainPattern};

use crate::domain::{TabId, WindowId};

/// Message `type` for a tab-focus report.
pub const FOCUS_TYPE: &str = "focus";
/// Message `type` for a tab-unfocus report.
pub const UNFOCUS_TYPE: &str = "unfocus";
/// Message `type` for a daemon-originated block transition.
pub const DOMAIN_BLOCKED_TYPE: &str = "domain_blocked";
/// Message `type` for a daemon-connection status transition.
pub const DAEMON_STATUS_TYPE: &str = "daemon_status";

/// Failures at the extension JSON boundary.
#[derive(Debug, thiserror::Error)]
pub enum ExtensionMsgError {
    #[error("extension message is not valid JSON")]
    InvalidJson(#[from] serde_json::Error),
    #[error("unknown extension message type")]
    UnknownType,
    #[error("extension focus domain failed validation")]
    InvalidDomain(#[source] wellbeing_core::Error),
    #[error("extension message missing required field: {0}")]
    MissingField(&'static str),
}

/// A validated inbound extension message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionMsg {
    Focus {
        domain: DomainPattern,
        tab: TabId,
        window: WindowId,
    },
    Unfocus {
        tab: TabId,
        window: WindowId,
    },
}

/// Raw inbound shape; wrong-typed fields fail deserialization wholesale
/// and are dropped by the caller.
#[derive(Debug, Deserialize)]
struct RawExtensionMessage {
    #[serde(rename = "type")]
    kind: String,
    domain: Option<String>,
    #[serde(rename = "tabId")]
    tab_id: Option<u32>,
    #[serde(rename = "windowId")]
    window_id: Option<u32>,
}

fn required_tab_id(raw: &RawExtensionMessage) -> Result<TabId, ExtensionMsgError> {
    raw.tab_id
        .map(TabId::new)
        .ok_or(ExtensionMsgError::MissingField("tabId"))
}

fn required_window_id(raw: &RawExtensionMessage) -> Result<WindowId, ExtensionMsgError> {
    raw.window_id
        .map(WindowId::new)
        .ok_or(ExtensionMsgError::MissingField("windowId"))
}

fn required_domain(raw: &RawExtensionMessage) -> Result<DomainPattern, ExtensionMsgError> {
    let text = raw
        .domain
        .as_deref()
        .ok_or(ExtensionMsgError::MissingField("domain"))?;
    DomainPattern::new(text).map_err(ExtensionMsgError::InvalidDomain)
}

/// Parse and validate one extension JSON text into an [`ExtensionMsg`].
pub fn parse_extension_message(text: &str) -> Result<ExtensionMsg, ExtensionMsgError> {
    let raw: RawExtensionMessage = serde_json::from_str(text)?;
    match raw.kind.as_str() {
        FOCUS_TYPE => Ok(ExtensionMsg::Focus {
            domain: required_domain(&raw)?,
            tab: required_tab_id(&raw)?,
            window: required_window_id(&raw)?,
        }),
        UNFOCUS_TYPE => Ok(ExtensionMsg::Unfocus {
            tab: required_tab_id(&raw)?,
            window: required_window_id(&raw)?,
        }),
        _other => Err(ExtensionMsgError::UnknownType),
    }
}

/// Outbound `domain_blocked` frame payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DomainBlockedMessage {
    #[serde(rename = "type")]
    kind: &'static str,
    domain: String,
    blocked: bool,
    reason: u8,
}

impl DomainBlockedMessage {
    /// Build from a daemon `DomainBlocked` transition; the reason is
    /// forwarded as its numeric `BlockReason` byte (Q4/Q15).
    pub fn new(domain: &DomainPattern, blocked: bool, reason: BlockReason) -> Self {
        Self {
            kind: DOMAIN_BLOCKED_TYPE,
            domain: domain.as_str().to_owned(),
            blocked,
            reason: u8::from(reason),
        }
    }

    /// Serialize to the JSON text carried inside one native-messaging frame.
    pub fn to_json(&self) -> Result<String, ExtensionMsgError> {
        Ok(serde_json::to_string(self)?)
    }
}

/// Outbound `daemon_status` frame payload: whether the bridge is
/// currently able to emit to the daemon (registered + bus selected).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DaemonStatusMessage {
    #[serde(rename = "type")]
    kind: &'static str,
    connected: bool,
}

impl DaemonStatusMessage {
    /// Build from the link's current emit gate.
    pub fn new(connected: bool) -> Self {
        Self {
            kind: DAEMON_STATUS_TYPE,
            connected,
        }
    }

    /// Serialize to the JSON text carried inside one native-messaging frame.
    pub fn to_json(&self) -> Result<String, ExtensionMsgError> {
        Ok(serde_json::to_string(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_message_parses_with_validated_domain_and_ids() {
        // Given a well-formed focus report.
        let parsed = parse_extension_message(
            r#"{"type":"focus","domain":"Example.COM","tabId":7,"windowId":1}"#,
        );

        // Then it validates, normalizing the host via DomainPattern.
        match parsed {
            Ok(ExtensionMsg::Focus {
                domain,
                tab,
                window,
            }) => {
                assert_eq!(domain.as_str(), "example.com");
                assert_eq!(tab, TabId::new(7));
                assert_eq!(window, WindowId::new(1));
            }
            other => panic!("expected Focus, got {other:?}"),
        }
    }

    #[test]
    fn unfocus_message_parses_without_domain() {
        // Given an unfocus report with no domain field.
        let parsed = parse_extension_message(r#"{"type":"unfocus","tabId":7,"windowId":1}"#);

        // Then it parses into Unfocus carrying both ids.
        match parsed {
            Ok(ExtensionMsg::Unfocus { tab, window }) => {
                assert_eq!(tab, TabId::new(7));
                assert_eq!(window, WindowId::new(1));
            }
            other => panic!("expected Unfocus, got {other:?}"),
        }
    }

    #[test]
    fn unfocus_message_ignores_a_stray_domain_field() {
        // Given an unfocus report that still carries a domain.
        let parsed = parse_extension_message(
            r#"{"type":"unfocus","domain":"x.com","tabId":3,"windowId":2}"#,
        );

        // Then the domain is ignored and the ids still parse.
        assert!(matches!(
            parsed,
            Ok(ExtensionMsg::Unfocus { tab, window })
                if tab == TabId::new(3) && window == WindowId::new(2)
        ));
    }

    #[test]
    fn focus_with_invalid_domain_is_rejected() {
        // Given a focus report whose host fails DomainPattern validation.
        let parsed = parse_extension_message(
            r#"{"type":"focus","domain":"bad/domain","tabId":7,"windowId":1}"#,
        );

        // Then parsing fails so the caller drops it without a signal.
        assert!(matches!(parsed, Err(ExtensionMsgError::InvalidDomain(_))));
    }

    #[test]
    fn focus_without_domain_is_rejected() {
        // Given a focus report missing its domain.
        let parsed = parse_extension_message(r#"{"type":"focus","tabId":7,"windowId":1}"#);

        // Then the missing field is named.
        assert!(matches!(
            parsed,
            Err(ExtensionMsgError::MissingField("domain"))
        ));
    }

    #[test]
    fn messages_with_missing_or_wrong_typed_ids_are_rejected() {
        // Given reports with a missing id, a string id, and a negative id.
        let missing =
            parse_extension_message(r#"{"type":"focus","domain":"example.com","windowId":1}"#);
        let stringy = parse_extension_message(
            r#"{"type":"focus","domain":"example.com","tabId":"7","windowId":1}"#,
        );
        let negative = parse_extension_message(
            r#"{"type":"focus","domain":"example.com","tabId":-1,"windowId":1}"#,
        );

        // Then each is rejected at the boundary.
        assert!(matches!(
            missing,
            Err(ExtensionMsgError::MissingField("tabId"))
        ));
        assert!(matches!(stringy, Err(ExtensionMsgError::InvalidJson(_))));
        assert!(matches!(negative, Err(ExtensionMsgError::InvalidJson(_))));
    }

    #[test]
    fn unknown_type_and_malformed_json_are_rejected() {
        // Given an unknown type and non-JSON input.
        let unknown = parse_extension_message(r#"{"type":"hover","tabId":7,"windowId":1}"#);
        let malformed = parse_extension_message("not json");

        // Then both are rejected distinctly.
        assert!(matches!(unknown, Err(ExtensionMsgError::UnknownType)));
        assert!(matches!(malformed, Err(ExtensionMsgError::InvalidJson(_))));
    }

    #[test]
    fn domain_blocked_message_serializes_to_pinned_shape() {
        // Given a daemon block transition.
        let domain = DomainPattern::new("example.com").expect("valid domain");
        let text = DomainBlockedMessage::new(&domain, true, BlockReason::DomainBlock)
            .to_json()
            .expect("serialize outbound");

        // Then it matches the Q15 wire shape exactly.
        assert_eq!(
            text,
            r#"{"type":"domain_blocked","domain":"example.com","blocked":true,"reason":4}"#
        );
    }

    #[test]
    fn daemon_status_message_serializes_to_pinned_shape() {
        // Given both daemon-connection values.
        let connected = DaemonStatusMessage::new(true)
            .to_json()
            .expect("serialize outbound");
        let disconnected = DaemonStatusMessage::new(false)
            .to_json()
            .expect("serialize outbound");

        // Then each matches the wire shape exactly.
        assert_eq!(connected, r#"{"type":"daemon_status","connected":true}"#);
        assert_eq!(
            disconnected,
            r#"{"type":"daemon_status","connected":false}"#
        );
    }
}
