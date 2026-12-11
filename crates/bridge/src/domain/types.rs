//! Identifier newtypes at the extension boundary.
//!
//! Raw extension JSON carries bare `u32` ids; everything past the
//! parse boundary speaks in these validated wrappers so a tab id can
//! never be passed where a window id belongs.

use std::fmt;

/// Browser tab identifier (`tabId` in extension JSON).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TabId(u32);

impl TabId {
    /// Wrap a raw tab id from the extension boundary.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// The raw `u32` for the `DomainEvent` wire.
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl fmt::Display for TabId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Browser window identifier (`windowId` in extension JSON).
///
/// Window identity is extension↔bridge local only; it rides the
/// focused-domain state but never the D-Bus wire (Q15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowId(u32);

impl WindowId {
    /// Wrap a raw window id from the extension boundary.
    pub const fn new(raw: u32) -> Self {
        Self(raw)
    }

    /// The raw `u32` as reported by the extension.
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl fmt::Display for WindowId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_id_wraps_and_reads_back_raw_value() {
        // Given a raw tab id from extension JSON.
        let tab = TabId::new(7);

        // Then it round-trips through the newtype unchanged.
        assert_eq!(tab.get(), 7);
        assert_eq!(tab.to_string(), "7");
    }

    #[test]
    fn window_id_wraps_and_reads_back_raw_value() {
        // Given a raw window id from extension JSON.
        let window = WindowId::new(1);

        // Then it round-trips through the newtype unchanged.
        assert_eq!(window.get(), 1);
        assert_eq!(window.to_string(), "1");
    }
}
