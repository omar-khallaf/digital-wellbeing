//! App shell domain types — pure data structures with no GPUI dependency.
//!
//! These types define the shell-level wiring between dashboard, policies,
//! and reports screens. `RenderMode` and `Tab` are the top-level navigation
//! primitives; `AppState` is a minimal shared state (just connection info
//! and selected range — all data lives in the per-flow ViewModels).

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use crate::dbus;
use tokio::sync::RwLock;
use wellbeing_core::DateRange;

/// Runtime mode determined by getuid().
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderMode {
    Admin,
    User,
}

impl RenderMode {
    pub fn detect() -> Self {
        if nix::unistd::Uid::current().is_root() {
            RenderMode::Admin
        } else {
            RenderMode::User
        }
    }

    pub fn is_admin(&self) -> bool {
        matches!(self, RenderMode::Admin)
    }
}

/// Active tab in the app shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Dashboard,
    Policies,
    Reports,
}

impl Tab {
    /// Stable code for the shared active-screen flag (`AtomicU8`)
    /// read by background flows to defer fetches for hidden screens.
    pub fn code(self) -> u8 {
        match self {
            Tab::Dashboard => 0,
            Tab::Policies => 1,
            Tab::Reports => 2,
        }
    }

    /// Whether the shared active-screen flag currently names this tab.
    pub fn is_active(self, active_tab: &AtomicU8) -> bool {
        active_tab.load(Ordering::Relaxed) == self.code()
    }

    pub fn all() -> &'static [Tab] {
        &[Tab::Dashboard, Tab::Policies, Tab::Reports]
    }

    pub fn label(&self) -> &'static str {
        match self {
            Tab::Dashboard => "Dashboard",
            Tab::Policies => "Policies",
            Tab::Reports => "Reports",
        }
    }

    pub fn icon(&self) -> &'static str {
        match self {
            Tab::Dashboard => "\u{25cf}",
            Tab::Policies => "\u{2699}",
            Tab::Reports => "\u{1f4ca}",
        }
    }
}

/// Pointer-identity change gate for `Arc` watch payloads: a
/// republished identical Arc (same allocation) is a no-op update.
pub fn arc_payload_changed<T>(prev: &Option<Arc<T>>, next: &Option<Arc<T>>) -> bool {
    match (prev, next) {
        (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
        (None, None) => false,
        (Some(_), None) | (None, Some(_)) => true,
    }
}

/// Minimal shared state between the GPUI entity and background flows.
///
/// No data caches — all screen data lives in per-flow ViewModels emitted
/// through channels.  This struct only carries the date range (which both
/// the dashboard and reports flows need) and connection metadata for the
/// status banner.
pub struct AppState {
    pub mode: RenderMode,
    pub uid: u32,
    pub selected_range: Arc<RwLock<DateRange>>,
    pub daemon_available: Arc<RwLock<bool>>,
    pub connection_status: Arc<RwLock<dbus::ConnectionStatus>>,
    /// Active screen ([`Tab::code`]), written by `App::switch_tab` and
    /// read by each flow before fetching: hidden screens defer instead
    /// of full-fetching on every signal.
    pub active_tab: Arc<AtomicU8>,
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given each Tab
    // When its code is stored in the shared active-screen flag
    // Then is_active is true only for that tab (codes round-trip and
    // are pairwise distinct, so flows gate on the right screen).
    #[test]
    fn tab_code_round_trips_through_active_flag() {
        let flag = AtomicU8::new(Tab::Dashboard.code());
        assert!(Tab::Dashboard.is_active(&flag));
        assert!(!Tab::Policies.is_active(&flag));
        assert!(!Tab::Reports.is_active(&flag));

        flag.store(Tab::Reports.code(), Ordering::Relaxed);
        assert!(Tab::Reports.is_active(&flag));
        assert!(!Tab::Dashboard.is_active(&flag));

        let codes = [
            Tab::Dashboard.code(),
            Tab::Policies.code(),
            Tab::Reports.code(),
        ];
        assert_eq!(codes[0], codes[1] - 1);
        assert_eq!(codes[1], codes[2] - 1);
    }

    // Given the previous and next watch payloads in each combination
    // When arc_payload_changed gates them
    // Then only a different Arc allocation (or Some<->None transition)
    // counts as changed; the identical Arc and None->None do not.
    #[test]
    fn arc_payload_changed_truth_table() {
        let a = Arc::new(1u8);
        let b = Arc::new(1u8);
        assert!(!arc_payload_changed::<u8>(&None, &None));
        assert!(!arc_payload_changed(&Some(a.clone()), &Some(a.clone())));
        assert!(arc_payload_changed(&Some(a.clone()), &Some(b.clone())));
        assert!(arc_payload_changed(&Some(a), &None));
        assert!(arc_payload_changed(&None, &Some(b)));
    }
}
