//! Shared D-Bus constants for the Digital Wellbeing system.
//! Single source of truth for all bus names, object paths, signal names,
//! and property names used across daemon, GUI, and plugin IPC.

// ── Daemon (Controller) interface ────────────────────────────────────────────

pub const DAEMON_INTERFACE: &str = "org.wellbeing.v1.Controller";

pub const DAEMON_OBJECT_PATH: &str = "/org/wellbeing/Controller";

pub const DAEMON_BUS_NAME: &str = "org.wellbeing.v1.Controller";

// ── Plugin interface ───────────────────────────────────────────────

/// Well-known D-Bus interface name for the compositor plugin's Plugin API.
pub const PLUGIN_INTERFACE: &str = "org.wellbeing.v1.Plugin";

pub const PLUGIN_OBJECT_PATH: &str = "/org/wellbeing/Plugin";

// ── Bridge interface ─────────────────────────────────────────────────────────

/// Well-known D-Bus interface name for the browser bridge's DomainEvent API.
pub const BRIDGE_INTERFACE: &str = "org.wellbeing.v1.Bridge";

pub const BRIDGE_OBJECT_PATH: &str = "/org/wellbeing/Bridge";

/// Name of the bridge `DomainEvent` signal.
pub const DOMAIN_EVENT_SIGNAL: &str = "DomainEvent";

// ── Signal names on the Controller interface ─────────────────────────────────

/// Emitted when an app becomes blocked for a user.
pub const APP_BLOCKED_SIGNAL: &str = "AppBlocked";

/// Emitted when a policy is created, updated, or deleted.
pub const POLICY_CHANGED_SIGNAL: &str = "PolicyChanged";

/// Emitted when a domain becomes blocked for a user.
pub const DOMAIN_BLOCKED_SIGNAL: &str = "DomainBlocked";

/// Emitted every minute tick for each tracked user with fresh usage totals.
pub const USAGE_UPDATED_SIGNAL: &str = "UsageUpdated";

/// Emitted when a browser bridge registers or unregisters for a user;
/// the payload is the post-change [`GET_BRIDGE_STATUS_METHOD`] truth
/// for that uid. Additive wire change: older GUIs ignore the unknown
/// signal, and a newer GUI against an older daemon simply never
/// receives it (its fetches keep the flag current).
pub const BRIDGE_STATUS_CHANGED_SIGNAL: &str = "BridgeStatusChanged";

// ── Method names on the Controller interface ─────────────────────────────────

/// Returns all blocked apps across users.
pub const GET_BLOCKED_APPS_METHOD: &str = "GetBlockedApps";

/// Returns blocked apps for a single user.
pub const GET_BLOCKED_APPS_FOR_USER_METHOD: &str = "GetBlockedAppsForUser";

/// Registers the compositor bridge so the daemon can push block state.
pub const REGISTER_BRIDGE_METHOD: &str = "RegisterBridge";

/// Bridge liveness ping to the daemon (no args, no return). Deliberate
/// wire addition scoped to this method only: the bridge initiates the
/// call, so liveness never depends on the daemon probing back into
/// the bridge over a bus direction that may be broker-blocked.
pub const PING_BRIDGE_METHOD: &str = "PingBridge";

/// Returns the bridge's currently focused domain as a `(usu)` struct,
/// mirroring the plugin's `GetFocusState` probe.
pub const GET_CURRENT_DOMAIN_METHOD: &str = "GetCurrentDomain";

/// Asks the session agent for a uid to display a notification: title
/// and body strings, no return payload (failure is a D-Bus error
/// reply). Both the plugin (`Plugin` interface) and the browser
/// bridge (`Bridge` interface) expose this same member name; the
/// distinct interfaces disambiguate which agent receives the call.
pub const NOTIFY_USER_METHOD: &str = "NotifyUser";

/// Returns policies for the calling user.
pub const LIST_POLICIES_METHOD: &str = "ListPolicies";

/// Returns policies for a single user (root only).
pub const LIST_POLICIES_FOR_USER_METHOD: &str = "ListPoliciesForUser";

/// Creates a policy owned by the calling user.
pub const CREATE_POLICY_METHOD: &str = "CreatePolicy";

/// Creates a policy for a single user (root only).
pub const CREATE_POLICY_FOR_USER_METHOD: &str = "CreatePolicyForUser";

/// Updates a policy owned by the calling user (root bypasses ownership).
pub const UPDATE_POLICY_METHOD: &str = "UpdatePolicy";

/// Updates a user's policy (root only).
pub const UPDATE_POLICY_FOR_USER_METHOD: &str = "UpdatePolicyForUser";

/// Deletes a policy owned by the calling user (root bypasses ownership).
pub const DELETE_POLICY_METHOD: &str = "DeletePolicy";

/// Deletes a user's policy (root only).
pub const DELETE_POLICY_FOR_USER_METHOD: &str = "DeletePolicyForUser";

/// Registers the compositor plugin.
pub const REGISTER_PLUGIN_METHOD: &str = "RegisterPlugin";

/// Returns all blocked domains across users.
pub const GET_BLOCKED_DOMAINS_METHOD: &str = "GetBlockedDomains";

/// Returns blocked domains for a single user.
pub const GET_BLOCKED_DOMAINS_FOR_USER_METHOD: &str = "GetBlockedDomainsForUser";

/// Returns whether a browser bridge is registered for the calling user.
pub const GET_BRIDGE_STATUS_METHOD: &str = "GetBridgeStatus";

/// Returns whether a browser bridge is registered for a single user (root only).
pub const GET_BRIDGE_STATUS_FOR_USER_METHOD: &str = "GetBridgeStatusForUser";

/// Returns per-domain usage aggregated across a date range.
pub const GET_DOMAIN_USAGE_RANGE_METHOD: &str = "GetDomainUsageRange";

/// Returns per-domain usage for a single user (root only).
pub const GET_DOMAIN_USAGE_RANGE_FOR_USER_METHOD: &str = "GetDomainUsageRangeForUser";

/// Returns the trailing open-focus seed strictly before a timestamp.
pub const GET_PRE_MIDNIGHT_SEED_METHOD: &str = "GetPreMidnightSeed";

/// Returns the trailing open-focus seed for a single user (root only).
pub const GET_PRE_MIDNIGHT_SEED_FOR_USER_METHOD: &str = "GetPreMidnightSeedForUser";

// ── Signal names on the Plugin interface ────────────────────────────────────

/// Name of the unified `event` signal.
pub const EVENT_SIGNAL: &str = "Event";

// ── Property names ───────────────────────────────────────────────────────────

/// Read-only property on the Plugin interface exposing current session state.
pub const CURRENT_SESSION_PROPERTY: &str = "CurrentSession";

// ═════════════════════════════════════════════════════════════════════════════
// Unified event signal.
//
// The `event` signal carries a D-Bus struct with 4 fields:
//   (u:tag, s:app_class, s:title, u:power_tag)
//
// Signature: `(ussu)`

pub const EVENT_STRUCT_SIGNATURE: &str = "(ussu)";

/// Event tag for Focus — a window received focus. Applies to `uid`.
/// Relevant fields: app_class, title
pub const EVENT_TAG_FOCUS: u32 = 0;

/// Event tag for Unfocus — all windows for `uid` lost focus (desktop shown).
/// Relevant fields: uid only.
pub const EVENT_TAG_UNFOCUS: u32 = 1;

/// Event tag for Block — focus changed to a blocked window (overlay shown).
/// Relevant fields: app_class, title, uid.
pub const EVENT_TAG_BLOCK: u32 = 2;

/// Event tag for Idle — user activity stopped for `uid`.
/// Relevant fields: uid only.
pub const EVENT_TAG_IDLE: u32 = 3;

/// Event tag for Resume — user activity resumed for `uid`.
/// Relevant fields: uid only.
pub const EVENT_TAG_RESUME: u32 = 4;

/// Event tag for LogOut — user session `uid` logged out.
/// Relevant fields: uid only.
pub const EVENT_TAG_LOGOUT: u32 = 5;

/// Event tag for PowerEvent — system power-state change affecting `uid`.
/// Relevant fields: uid, power_tag.
pub const EVENT_TAG_POWER: u32 = 6;

/// Event tag for Locked — session locked (screen saver / logind lock).
/// Relevant fields: uid only.
pub const EVENT_TAG_LOCKED: u32 = 7;

// ── Power tags (inner discriminator for EVENT_TAG_POWER) ─────────────────────

pub const EVENT_POWER_SUSPEND: u32 = 0;

pub const EVENT_POWER_HIBERNATE: u32 = 1;

pub const EVENT_POWER_SHUTDOWN: u32 = 2;

// ── Event struct field indices ───────────────────────────────────────────────

/// Index: tag (u32) — PlatformEvent variant discriminator.
pub const EVENT_FIELD_TAG: usize = 0;

/// Index: app_class (string) — application ID (Focus, Block).
pub const EVENT_FIELD_APP_ID: usize = 1;

/// Index: title (string) — window title (Focus, Block).
pub const EVENT_FIELD_TITLE: usize = 2;

/// Index: power_tag (u32) — inner discriminator for PowerEvent (Suspend/Hibernate/Shutdown).
pub const EVENT_FIELD_POWER_TAG: usize = 3;

pub const EVENT_STRUCT_FIELD_COUNT: usize = 4;

// ═════════════════════════════════════════════════════════════════════════════
// Bridge `DomainEvent` signal.
//
// Carries a D-Bus struct with 3 fields:
//   (u:tag, s:domain, u:tab_id)
//
// Signature: `(usu)`

pub const DOMAIN_EVENT_STRUCT_SIGNATURE: &str = "(usu)";

/// DomainEvent tag for Focus — a tab showing `domain` gained focus.
pub const DOMAIN_EVENT_TAG_FOCUS: u32 = 0;

/// DomainEvent tag for Unfocus — no tab is focused for the bridge uid.
pub const DOMAIN_EVENT_TAG_UNFOCUS: u32 = 1;

/// DomainEvent tag for Block — bridge-side notice that a domain is blocked.
pub const DOMAIN_EVENT_TAG_BLOCK: u32 = 2;

/// Index: tag (u32) — DomainEvent variant discriminator.
pub const DOMAIN_EVENT_FIELD_TAG: usize = 0;

/// Index: domain (string) — focused domain (Focus, Block).
pub const DOMAIN_EVENT_FIELD_DOMAIN: usize = 1;

/// Index: tab_id (u32) — originating tab identifier.
pub const DOMAIN_EVENT_FIELD_TAB_ID: usize = 2;

pub const DOMAIN_EVENT_STRUCT_FIELD_COUNT: usize = 3;

// ═════════════════════════════════════════════════════════════════════════════
// D-Bus type signatures (cross-language contract)
//
// These string constants pin the D-Bus wire signatures that both Rust (zvariant)
// and C++ (sdbus-c++) must agree on.  Change with extreme care — the compositor
// plugin will get "Failed to enter a container" / "Failed to open a variant"
// serialization errors if these diverge.
// ═════════════════════════════════════════════════════════════════════════════

/// D-Bus struct signature for BlockedAppEntry: (string, int64, uint8, uint64).
/// `s` = AppClass (string), `x` = PolicyId (int64), `y` = BlockReason (uint8),
/// `t` = blocked_since (uint64).
/// Must match C++ tuple type in handleGetBlockedAppsReply (dbus_thread.cpp).
pub const BLOCKED_APP_SIGNATURE: &str = "(sxyt)";

// ═════════════════════════════════════════════════════════════════════════════
// FocusChanged constants.
// ═════════════════════════════════════════════════════════════════════════════

pub const FOCUS_TAG_DESKTOP: u32 = 0;

pub const FOCUS_TAG_APP: u32 = 1;

pub const FOCUS_TAG_BLOCKED: u32 = 2;

pub const FOCUS_FIELD_TAG: usize = 0;

pub const FOCUS_FIELD_APP_ID: usize = 1;

pub const FOCUS_FIELD_TITLE: usize = 2;

pub const FOCUS_FIELD_PID: usize = 3;

pub const FOCUS_FIELD_UID: usize = 4;

pub const FOCUS_STRUCT_FIELD_COUNT: usize = 5;

pub const FOCUS_STRUCT_SIGNATURE: &str = "(ussuu)";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_names_match_controller_contract() {
        assert_eq!(APP_BLOCKED_SIGNAL, "AppBlocked");
        assert_eq!(POLICY_CHANGED_SIGNAL, "PolicyChanged");
        assert_eq!(DOMAIN_BLOCKED_SIGNAL, "DomainBlocked");
        assert_eq!(USAGE_UPDATED_SIGNAL, "UsageUpdated");
        assert_eq!(BRIDGE_STATUS_CHANGED_SIGNAL, "BridgeStatusChanged");
    }

    #[test]
    fn method_names_match_controller_contract() {
        assert_eq!(GET_BLOCKED_APPS_METHOD, "GetBlockedApps");
        assert_eq!(GET_BLOCKED_APPS_FOR_USER_METHOD, "GetBlockedAppsForUser");
        assert_eq!(REGISTER_BRIDGE_METHOD, "RegisterBridge");
        assert_eq!(PING_BRIDGE_METHOD, "PingBridge");
        assert_eq!(LIST_POLICIES_METHOD, "ListPolicies");
        assert_eq!(LIST_POLICIES_FOR_USER_METHOD, "ListPoliciesForUser");
        assert_eq!(CREATE_POLICY_METHOD, "CreatePolicy");
        assert_eq!(CREATE_POLICY_FOR_USER_METHOD, "CreatePolicyForUser");
        assert_eq!(UPDATE_POLICY_METHOD, "UpdatePolicy");
        assert_eq!(UPDATE_POLICY_FOR_USER_METHOD, "UpdatePolicyForUser");
        assert_eq!(DELETE_POLICY_METHOD, "DeletePolicy");
        assert_eq!(DELETE_POLICY_FOR_USER_METHOD, "DeletePolicyForUser");
        assert_eq!(REGISTER_PLUGIN_METHOD, "RegisterPlugin");
        assert_eq!(GET_BLOCKED_DOMAINS_METHOD, "GetBlockedDomains");
        assert_eq!(
            GET_BLOCKED_DOMAINS_FOR_USER_METHOD,
            "GetBlockedDomainsForUser"
        );
        assert_eq!(GET_DOMAIN_USAGE_RANGE_METHOD, "GetDomainUsageRange");
        assert_eq!(
            GET_DOMAIN_USAGE_RANGE_FOR_USER_METHOD,
            "GetDomainUsageRangeForUser"
        );
        assert_eq!(GET_BRIDGE_STATUS_METHOD, "GetBridgeStatus");
        assert_eq!(GET_BRIDGE_STATUS_FOR_USER_METHOD, "GetBridgeStatusForUser");
        assert_eq!(GET_PRE_MIDNIGHT_SEED_METHOD, "GetPreMidnightSeed");
        assert_eq!(
            GET_PRE_MIDNIGHT_SEED_FOR_USER_METHOD,
            "GetPreMidnightSeedForUser"
        );
    }

    #[test]
    fn bridge_contract_constants_match_roadmap() {
        assert_eq!(BRIDGE_INTERFACE, "org.wellbeing.v1.Bridge");
        assert_eq!(GET_CURRENT_DOMAIN_METHOD, "GetCurrentDomain");
        // One member name shared by both session-agent interfaces.
        assert_eq!(NOTIFY_USER_METHOD, "NotifyUser");
        assert_ne!(PLUGIN_INTERFACE, BRIDGE_INTERFACE);
        assert_eq!(DOMAIN_EVENT_SIGNAL, "DomainEvent");
        assert_eq!(DOMAIN_EVENT_STRUCT_SIGNATURE, "(usu)");
        assert_eq!(DOMAIN_EVENT_TAG_FOCUS, 0);
        assert_eq!(DOMAIN_EVENT_TAG_UNFOCUS, 1);
        assert_eq!(DOMAIN_EVENT_TAG_BLOCK, 2);
        assert_eq!(DOMAIN_EVENT_STRUCT_FIELD_COUNT, 3);
    }

    #[test]
    fn blocked_app_signature_unchanged() {
        assert_eq!(BLOCKED_APP_SIGNATURE, "(sxyt)");
    }
}
