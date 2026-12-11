//! Single-foreground focused-domain state (Q2).
//!
//! One tab is foreground at a time per uid; a focus report replaces
//! it, an unfocus report clears it. The probe/resync payload builder
//! is the shared `(tag, domain, tab_id)` shape used by both
//! `GetCurrentDomain` and the register-reply resync re-emit.

use std::sync::{Arc, Mutex};

use wellbeing_core::dbus_constants::{DOMAIN_EVENT_TAG_FOCUS, DOMAIN_EVENT_TAG_UNFOCUS};

use crate::domain::{FocusedDomain, TabId};

/// Pure foreground state; wrapped by [`SharedFocusedState`] for
/// cross-task sharing.
#[derive(Debug, Clone, Default)]
pub struct FocusedState {
    current: Option<FocusedDomain>,
}

impl FocusedState {
    /// Empty foreground (no tab focused).
    pub fn new() -> Self {
        Self { current: None }
    }

    /// The currently focused domain, if any.
    pub fn current(&self) -> Option<&FocusedDomain> {
        self.current.as_ref()
    }

    /// A focus report becomes the foreground subject.
    pub fn on_focus(&mut self, focused: FocusedDomain) {
        self.current = Some(focused);
    }

    /// An unfocus report clears the foreground subject
    /// (single-foreground model, Q2) and returns the cleared entry.
    pub fn on_unfocus(&mut self) -> Option<FocusedDomain> {
        self.current.take()
    }

    /// `(tag, domain, tab_id)` payload: focused ⇒ tag 0 with the
    /// validated host; none ⇒ tag 1 with an empty domain and tab 0 —
    /// the exact `GetFocusState` unfocus-empty mirror.
    pub fn probe_payload(&self) -> (u32, String, u32) {
        match &self.current {
            Some(focused) => (
                DOMAIN_EVENT_TAG_FOCUS,
                focused.host().as_str().to_owned(),
                focused.tab().get(),
            ),
            None => (DOMAIN_EVENT_TAG_UNFOCUS, String::new(), 0),
        }
    }
}

/// Cloneable shared handle over [`FocusedState`]; the mutex is held
/// only for claim/swap, never across an await.
#[derive(Debug, Clone)]
pub struct SharedFocusedState {
    inner: Arc<Mutex<FocusedState>>,
}

impl SharedFocusedState {
    /// A fresh, empty shared foreground state.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(FocusedState::new())),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FocusedState> {
        // A poisoned lock means a holder panicked mid-swap; the state
        // is still structurally valid, so recover the guard.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Snapshot of the current focused domain, if any.
    pub fn current(&self) -> Option<FocusedDomain> {
        self.lock().current().cloned()
    }

    /// Record a focus report as the foreground subject.
    pub fn on_focus(&self, focused: FocusedDomain) {
        self.lock().on_focus(focused);
    }

    /// Clear the foreground subject; returns the cleared entry.
    pub fn on_unfocus(&self) -> Option<FocusedDomain> {
        self.lock().on_unfocus()
    }

    /// Cleared tab of an unfocus report: the tab that was foreground,
    /// or the reporting tab when nothing was tracked.
    pub fn cleared_tab(&self, reporting: TabId) -> TabId {
        match self.on_unfocus() {
            Some(cleared) => cleared.tab(),
            None => reporting,
        }
    }

    /// Probe/resync payload for the current foreground (see
    /// [`FocusedState::probe_payload`]).
    pub fn probe_payload(&self) -> (u32, String, u32) {
        self.lock().probe_payload()
    }
}

impl Default for SharedFocusedState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::WindowId;
    use wellbeing_core::DomainPattern;

    fn example(tab: u32) -> FocusedDomain {
        FocusedDomain::new(
            DomainPattern::new("example.com").expect("valid domain"),
            TabId::new(tab),
            WindowId::new(1),
        )
    }

    #[test]
    fn focus_sets_current_and_probe_payload_is_focus_tag() {
        // Given an empty state and a focus report.
        let mut state = FocusedState::new();
        state.on_focus(example(7));

        // Then the report is current and probes as (0, host, tab).
        assert_eq!(state.current().map(|f| f.tab()), Some(TabId::new(7)));
        assert_eq!(
            state.probe_payload(),
            (0, "example.com".to_owned(), 7),
            "focused probe payload"
        );
    }

    #[test]
    fn second_focus_replaces_first() {
        // Given a tracked focus, When a new focus report arrives,
        // Then the newer report is the foreground subject.
        let mut state = FocusedState::new();
        state.on_focus(example(7));
        state.on_focus(FocusedDomain::new(
            DomainPattern::new("other.org").expect("valid domain"),
            TabId::new(9),
            WindowId::new(2),
        ));

        assert_eq!(state.probe_payload(), (0, "other.org".to_owned(), 9));
    }

    #[test]
    fn unfocus_clears_current_and_probes_as_unfocus_empty() {
        // Given a tracked focus, When unfocus arrives,
        // Then the cleared entry is returned and probes empty.
        let mut state = FocusedState::new();
        state.on_focus(example(7));
        let cleared = state.on_unfocus();

        assert_eq!(cleared.map(|f| f.tab()), Some(TabId::new(7)));
        assert!(state.current().is_none());
        assert_eq!(state.probe_payload(), (1, String::new(), 0));
    }

    #[test]
    fn unfocus_on_empty_state_clears_nothing() {
        // Given no tracked focus, When unfocus arrives,
        // Then nothing is cleared and the probe stays unfocused.
        let mut state = FocusedState::new();

        assert!(state.on_unfocus().is_none());
        assert_eq!(state.probe_payload(), (1, String::new(), 0));
    }

    #[test]
    fn shared_state_cleared_tab_falls_back_to_reporting_tab() {
        // Given an empty shared state, When an unfocus reports tab 4,
        // Then the reporting tab is the cleared tab.
        let shared = SharedFocusedState::new();

        assert_eq!(shared.cleared_tab(TabId::new(4)), TabId::new(4));

        // Given a tracked focus on tab 7, When unfocus reports tab 4,
        // Then the tracked tab is the cleared one.
        shared.on_focus(example(7));
        assert_eq!(shared.cleared_tab(TabId::new(4)), TabId::new(7));
        assert!(shared.current().is_none());
    }
}
