//! Pure domain state for the bridge: the single foreground tab.

pub mod types;

pub use types::{TabId, WindowId};

use wellbeing_core::DomainPattern;

/// The one foreground subject for this uid (Q2): a validated host,
/// its tab, and the window the tab lives in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusedDomain {
    host: DomainPattern,
    tab: TabId,
    window: WindowId,
}

impl FocusedDomain {
    /// Assemble from boundary-validated parts.
    pub fn new(host: DomainPattern, tab: TabId, window: WindowId) -> Self {
        Self { host, tab, window }
    }

    /// The validated hostname.
    pub fn host(&self) -> &DomainPattern {
        &self.host
    }

    /// The focused tab.
    pub fn tab(&self) -> TabId {
        self.tab
    }

    /// The window containing the focused tab (bridge-local, Q15).
    pub fn window(&self) -> WindowId {
        self.window
    }
}
