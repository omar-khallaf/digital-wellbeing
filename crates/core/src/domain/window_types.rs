use serde::{Deserialize, Serialize};
use serde_repr::{Deserialize_repr, Serialize_repr};
use zvariant::{Type, Value};

use crate::valuetypes::*;

/// Reason why an app was blocked.
///
/// Serializes as [`u8`] on the D-Bus wire (`#[repr(u8)]`).  Domain code
/// matches on this enum; the integer conversion lives only at the D-Bus
/// boundary via [`From`]/[`TryFrom`].
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr, Type, Value)]
#[zvariant(signature = "y")]
pub enum BlockReason {
    AppTimeLimit = 0,
    CategoryTimeLimit = 1,
    AppBlock = 2,
    CategoryBlock = 3,
    DomainBlock = 4,
    DomainTimeLimit = 5,
}

impl From<BlockReason> for u8 {
    fn from(r: BlockReason) -> Self {
        r as u8
    }
}

impl TryFrom<u8> for BlockReason {
    type Error = &'static str;

    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            0 => Ok(BlockReason::AppTimeLimit),
            1 => Ok(BlockReason::CategoryTimeLimit),
            2 => Ok(BlockReason::AppBlock),
            3 => Ok(BlockReason::CategoryBlock),
            4 => Ok(BlockReason::DomainBlock),
            5 => Ok(BlockReason::DomainTimeLimit),
            _ => Err("unknown BlockReason discriminant"),
        }
    }
}

/// An entry in the blocked-apps map that is exposed over D-Bus.
///
/// All fields use validated domain types; the integer wire format is
/// handled by serde / zvariant at the D-Bus boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type, Value)]
pub struct BlockedAppEntry {
    pub app_class: AppClass,
    pub policy_id: PolicyId,
    pub reason: BlockReason,
    pub blocked_since: u64,
}

/// An entry in the blocked-domains map that is exposed over D-Bus.
///
/// Mirrors [`BlockedAppEntry`] with a domain pattern in place of the app class.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type, Value)]
pub struct BlockedDomainEntry {
    pub domain: DomainPattern,
    pub policy_id: PolicyId,
    pub reason: BlockReason,
    pub blocked_since: u64,
}

/// Payload for the `AppBlocked` D-Bus signal.
///
/// The D-Bus wire signature is `(usby)` — matching the field order below.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type, Value)]
pub struct AppBlockedSignal {
    pub uid: Uid,
    pub app_class: AppClass,
    pub blocked: bool,
    pub reason: BlockReason,
}

/// Payload for the `DomainBlocked` D-Bus signal.
///
/// The D-Bus wire signature is `(usby)` — matching the field order below.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type, Value)]
pub struct DomainBlockedSignal {
    pub uid: Uid,
    pub domain: DomainPattern,
    pub blocked: bool,
    pub reason: BlockReason,
}

/// Payload for the `PolicyChanged` D-Bus signal.
///
/// The D-Bus wire signature is `(u)` — the affected user id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type, Value)]
pub struct PolicyChangedSignal {
    pub uid: Uid,
}

/// Payload for the `UsageUpdated` D-Bus signal.
///
/// The D-Bus wire signature is `(u)` — the affected user id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type, Value)]
pub struct UsageUpdatedSignal {
    pub uid: Uid,
}

/// Payload for the `BridgeStatusChanged` D-Bus signal.
///
/// The D-Bus wire signature is `(ub)` — the affected user id and
/// whether a bridge is registered for it after the change.
/// Additive wire change: older GUIs ignore the unknown signal, and
/// a newer GUI against an older daemon simply never receives it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type, Value)]
pub struct BridgeStatusChangedSignal {
    pub uid: Uid,
    pub connected: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use zvariant::{DynamicType, LE, Value, to_bytes};

    #[test]
    fn app_blocked_signal_wire_signature() {
        let sig = AppBlockedSignal {
            uid: Uid(1000),
            app_class: AppClass::new("firefox").unwrap(),
            blocked: true,
            reason: BlockReason::AppBlock,
        };
        assert_eq!(sig.signature().to_string(), "(usby)");
    }

    #[test]
    fn app_blocked_signal_value_roundtrip() {
        let sig = AppBlockedSignal {
            uid: Uid(1000),
            app_class: AppClass::new("firefox").unwrap(),
            blocked: true,
            reason: BlockReason::AppBlock,
        };
        let val: Value<'_> = sig.clone().into();
        let decoded: AppBlockedSignal = val.try_into().expect("AppBlockedSignal from Value");
        assert_eq!(decoded.uid, sig.uid);
        assert_eq!(decoded.app_class, sig.app_class);
        assert_eq!(decoded.reason, sig.reason);
        let ctxt = zvariant::serialized::Context::new_dbus(LE, 0);
        let bytes = to_bytes(ctxt, &sig).expect("serialize AppBlockedSignal");
        let (back, _): (AppBlockedSignal, _) = bytes.deserialize().expect("deserialize");
        assert_eq!(back.uid, sig.uid);
        assert_eq!(back.app_class, sig.app_class);
    }

    #[test]
    fn blocked_domain_entry_wire_signature_and_roundtrip() {
        // Given an entry mirroring BlockedAppEntry shape.
        let entry = BlockedDomainEntry {
            domain: DomainPattern::new("reddit.com").unwrap(),
            policy_id: PolicyId(42),
            reason: BlockReason::DomainBlock,
            blocked_since: 1_700_000_000,
        };
        // When serialized over the D-Bus wire types.
        assert_eq!(entry.signature().to_string(), "(sxyt)");
        let val: Value<'_> = entry.clone().into();
        let decoded: BlockedDomainEntry = val.try_into().expect("BlockedDomainEntry from Value");
        let ctxt = zvariant::serialized::Context::new_dbus(LE, 0);
        let bytes = to_bytes(ctxt, &entry).expect("serialize BlockedDomainEntry");
        let (back, _): (BlockedDomainEntry, _) = bytes.deserialize().expect("deserialize");
        // Then every field round-trips.
        assert_eq!(decoded.domain, entry.domain);
        assert_eq!(decoded.policy_id, entry.policy_id);
        assert_eq!(decoded.reason, entry.reason);
        assert_eq!(back.blocked_since, entry.blocked_since);
        assert_eq!(back, entry);
    }

    #[test]
    fn domain_blocked_signal_wire_signature() {
        let sig = DomainBlockedSignal {
            uid: Uid(1000),
            domain: DomainPattern::new("reddit.com").unwrap(),
            blocked: true,
            reason: BlockReason::DomainBlock,
        };
        assert_eq!(sig.signature().to_string(), "(usby)");
    }

    #[test]
    fn domain_blocked_signal_value_roundtrip() {
        let sig = DomainBlockedSignal {
            uid: Uid(1000),
            domain: DomainPattern::new("reddit.com").unwrap(),
            blocked: true,
            reason: BlockReason::DomainBlock,
        };
        let val: Value<'_> = sig.clone().into();
        let decoded: DomainBlockedSignal = val.try_into().expect("DomainBlockedSignal from Value");
        assert_eq!(decoded.uid, sig.uid);
        assert_eq!(decoded.domain, sig.domain);
        assert_eq!(decoded.reason, sig.reason);
    }

    #[test]
    fn policy_changed_signal_wire_signature() {
        let sig = PolicyChangedSignal { uid: Uid(1000) };
        assert_eq!(sig.signature().to_string(), "(u)");
    }

    #[test]
    fn policy_changed_signal_value_roundtrip() {
        let sig = PolicyChangedSignal { uid: Uid(1000) };
        let val: Value<'_> = sig.clone().into();
        let decoded: PolicyChangedSignal = val.try_into().expect("PolicyChangedSignal from Value");
        assert_eq!(decoded.uid, sig.uid);
    }

    #[test]
    fn usage_updated_signal_wire_signature() {
        let sig = UsageUpdatedSignal { uid: Uid(1000) };
        assert_eq!(sig.signature().to_string(), "(u)");
    }

    #[test]
    fn usage_updated_signal_value_roundtrip() {
        let sig = UsageUpdatedSignal { uid: Uid(1000) };
        let val: Value<'_> = sig.clone().into();
        let decoded: UsageUpdatedSignal = val.try_into().expect("UsageUpdatedSignal from Value");
        assert_eq!(decoded.uid, sig.uid);
    }

    #[test]
    fn bridge_status_changed_signal_wire_signature() {
        let sig = BridgeStatusChangedSignal {
            uid: Uid(1000),
            connected: true,
        };
        assert_eq!(sig.signature().to_string(), "(ub)");
    }

    #[test]
    fn bridge_status_changed_signal_value_roundtrip() {
        // Given both connection states.
        for connected in [true, false] {
            let sig = BridgeStatusChangedSignal {
                uid: Uid(1000),
                connected,
            };
            // When serialized over the D-Bus wire types.
            let val: Value<'_> = sig.clone().into();
            let decoded: BridgeStatusChangedSignal = val
                .try_into()
                .expect("BridgeStatusChangedSignal from Value");
            let ctxt = zvariant::serialized::Context::new_dbus(LE, 0);
            let bytes = to_bytes(ctxt, &sig).expect("serialize BridgeStatusChangedSignal");
            let (back, _): (BridgeStatusChangedSignal, _) =
                bytes.deserialize().expect("deserialize");
            // Then every field round-trips.
            assert_eq!(decoded.uid, sig.uid);
            assert_eq!(decoded.connected, sig.connected);
            assert_eq!(back, sig);
        }
    }
}
