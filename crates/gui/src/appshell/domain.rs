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

/// Sidebar presentation width mode. Derived fresh per render from the
/// window width and the user's pin — never stored as a synced flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarMode {
    /// Icon rail (kit `COLLAPSED_WIDTH`, 48px).
    Icons,
    /// Full labelled sidebar (220px).
    Full,
}

impl SidebarMode {
    /// Window width at/above which auto mode expands the sidebar.
    pub const EXPAND_AT_PX: f32 = 900.0;
    /// Icon-rail width in px; matches the kit's `COLLAPSED_WIDTH`.
    pub const ICONS_WIDTH_PX: f32 = 48.0;
    /// Full sidebar width in px.
    pub const FULL_WIDTH_PX: f32 = 220.0;

    /// Auto mode for a window width: `Icons` below [`Self::EXPAND_AT_PX`],
    /// else `Full`. A pure function of width — it cannot oscillate, so no
    /// hysteresis is needed.
    pub fn auto(window_width_px: f32) -> Self {
        if window_width_px < Self::EXPAND_AT_PX {
            SidebarMode::Icons
        } else {
            SidebarMode::Full
        }
    }

    pub fn width_px(self) -> f32 {
        match self {
            SidebarMode::Icons => Self::ICONS_WIDTH_PX,
            SidebarMode::Full => Self::FULL_WIDTH_PX,
        }
    }

    pub fn opposite(self) -> Self {
        match self {
            SidebarMode::Icons => SidebarMode::Full,
            SidebarMode::Full => SidebarMode::Icons,
        }
    }

    pub fn is_icons(self) -> bool {
        matches!(self, SidebarMode::Icons)
    }
}

/// Session-only manual override of [`SidebarMode`]; a pin wins over the
/// width-derived auto mode until toggled again (no safety override).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarPin {
    Auto,
    Pinned(SidebarMode),
}

impl SidebarPin {
    /// Shared-flag codes (same `Arc<AtomicU8>` precedent as `Tab::code`):
    /// unknown codes read back as `Auto`, the pre-pin default.
    const CODE_AUTO: u8 = 0;
    const CODE_PINNED_ICONS: u8 = 1;
    const CODE_PINNED_FULL: u8 = 2;

    /// Effective mode for a window width: the pin when pinned, else auto.
    pub fn effective(self, window_width_px: f32) -> SidebarMode {
        match self {
            SidebarPin::Auto => SidebarMode::auto(window_width_px),
            SidebarPin::Pinned(mode) => mode,
        }
    }

    /// Pin to the opposite of the currently effective mode.
    pub fn toggled(self, window_width_px: f32) -> Self {
        SidebarPin::Pinned(self.effective(window_width_px).opposite())
    }

    pub fn code(self) -> u8 {
        match self {
            SidebarPin::Auto => Self::CODE_AUTO,
            SidebarPin::Pinned(SidebarMode::Icons) => Self::CODE_PINNED_ICONS,
            SidebarPin::Pinned(SidebarMode::Full) => Self::CODE_PINNED_FULL,
        }
    }

    pub fn from_code(code: u8) -> Self {
        match code {
            Self::CODE_PINNED_ICONS => SidebarPin::Pinned(SidebarMode::Icons),
            Self::CODE_PINNED_FULL => SidebarPin::Pinned(SidebarMode::Full),
            _ => SidebarPin::Auto,
        }
    }

    pub fn load(flag: &AtomicU8) -> Self {
        Self::from_code(flag.load(Ordering::Relaxed))
    }

    pub fn store(self, flag: &AtomicU8) {
        flag.store(self.code(), Ordering::Relaxed);
    }
}

/// Theme preference: follow the system color-scheme, or pin dark/light.
/// Session-only (no persistence); every launch starts at `FollowSystem`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemePreference {
    #[default]
    FollowSystem,
    Dark,
    Light,
}

impl ThemePreference {
    /// Effective dark/light resolution for a given system scheme.
    pub fn is_dark(self, system_dark: bool) -> bool {
        match self {
            ThemePreference::FollowSystem => system_dark,
            ThemePreference::Dark => true,
            ThemePreference::Light => false,
        }
    }

    /// Next preference in the sidebar cycle: System → Dark → Light → System.
    pub fn next(self) -> Self {
        match self {
            ThemePreference::FollowSystem => ThemePreference::Dark,
            ThemePreference::Dark => ThemePreference::Light,
            ThemePreference::Light => ThemePreference::FollowSystem,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ThemePreference::FollowSystem => "System",
            ThemePreference::Dark => "Dark",
            ThemePreference::Light => "Light",
        }
    }
}

/// Content-width layout tier. Composition is acyclic:
/// window width → [`SidebarMode`] → content width → `LayoutTier`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutTier {
    Compact,
    Regular,
    Wide,
}

impl LayoutTier {
    /// Horizontal chrome subtracted before tiering: 2 × 16px regular
    /// content padding, fixed pre-tier so the tier never feeds itself.
    pub const CONTENT_CHROME_PX: f32 = 32.0;
    pub const COMPACT_BELOW_PX: f32 = 640.0;
    pub const WIDE_AT_PX: f32 = 900.0;

    /// Tier for a content width: `Compact` below 640, `Wide` at 900+.
    pub fn from_content_width(content_width_px: f32) -> Self {
        if content_width_px < Self::COMPACT_BELOW_PX {
            LayoutTier::Compact
        } else if content_width_px < Self::WIDE_AT_PX {
            LayoutTier::Regular
        } else {
            LayoutTier::Wide
        }
    }

    /// Content width for a window width under a sidebar mode, floored
    /// at zero (a pinned full sidebar in a minimum-size window).
    pub fn content_width_px(window_width_px: f32, mode: SidebarMode) -> f32 {
        (window_width_px - mode.width_px() - Self::CONTENT_CHROME_PX).max(0.0)
    }

    /// `(effective sidebar mode, tier)` for a window width and pin —
    /// the one derivation every render runs.
    pub fn resolve(window_width_px: f32, pin: SidebarPin) -> (SidebarMode, LayoutTier) {
        let mode = pin.effective(window_width_px);
        let tier = Self::from_content_width(Self::content_width_px(window_width_px, mode));
        (mode, tier)
    }

    pub fn is_compact(self) -> bool {
        matches!(self, LayoutTier::Compact)
    }

    pub fn is_wide(self) -> bool {
        matches!(self, LayoutTier::Wide)
    }

    /// Fixed-height list card height: shorter in Compact so more fits
    /// above the fold at small heights (280px elsewhere, unchanged).
    pub fn list_height_px(self) -> f32 {
        match self {
            LayoutTier::Compact => 220.0,
            LayoutTier::Regular | LayoutTier::Wide => 280.0,
        }
    }

    /// Daily-bar chart height: shorter in Compact (300px elsewhere).
    pub fn daily_bar_height_px(self) -> f32 {
        match self {
            LayoutTier::Compact => 220.0,
            LayoutTier::Regular | LayoutTier::Wide => 300.0,
        }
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
    /// Sidebar pin ([`SidebarPin::code`]), written by the shell toggle
    /// handler and read fresh by every screen render so all tiers agree.
    pub sidebar_pin: Arc<AtomicU8>,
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

    // Given window widths either side of the expand threshold
    // When the auto sidebar mode is derived
    // Then 899px is Icons and 900px is Full.
    #[test]
    fn auto_sidebar_expands_at_900px() {
        assert_eq!(SidebarMode::auto(899.0), SidebarMode::Icons);
        assert_eq!(SidebarMode::auto(900.0), SidebarMode::Full);
        assert_eq!(SidebarMode::auto(320.0), SidebarMode::Icons);
        assert_eq!(SidebarMode::auto(1000.0), SidebarMode::Full);
    }

    // Given a pin
    // When the effective mode is derived at any window width
    // Then the pin wins over auto (Icons pinned at 1200 stays Icons;
    // Full pinned at 320 stays Full).
    #[test]
    fn pin_wins_over_auto() {
        let icons = SidebarPin::Pinned(SidebarMode::Icons);
        assert_eq!(icons.effective(1200.0), SidebarMode::Icons);
        let full = SidebarPin::Pinned(SidebarMode::Full);
        assert_eq!(full.effective(320.0), SidebarMode::Full);
        assert_eq!(SidebarPin::Auto.effective(899.0), SidebarMode::Icons);
        assert_eq!(SidebarPin::Auto.effective(900.0), SidebarMode::Full);
    }

    // Given the current effective mode
    // When the pin is toggled
    // Then it pins to the opposite of effective (Auto at 1000 pins
    // Icons; toggling again pins Full; Auto at 320 pins Full).
    #[test]
    fn toggle_pins_opposite_of_effective() {
        assert_eq!(
            SidebarPin::Auto.toggled(1000.0),
            SidebarPin::Pinned(SidebarMode::Icons)
        );
        assert_eq!(
            SidebarPin::Pinned(SidebarMode::Icons).toggled(1000.0),
            SidebarPin::Pinned(SidebarMode::Full)
        );
        assert_eq!(
            SidebarPin::Auto.toggled(320.0),
            SidebarPin::Pinned(SidebarMode::Full)
        );
    }

    // Given each pin value
    // When it round-trips through the shared AtomicU8 flag
    // Then it reads back unchanged, and an unknown code reads as Auto.
    #[test]
    fn pin_round_trips_through_shared_flag() {
        let flag = AtomicU8::new(SidebarPin::Auto.code());
        for pin in [
            SidebarPin::Auto,
            SidebarPin::Pinned(SidebarMode::Icons),
            SidebarPin::Pinned(SidebarMode::Full),
        ] {
            pin.store(&flag);
            assert_eq!(SidebarPin::load(&flag), pin);
        }
        flag.store(99, Ordering::Relaxed);
        assert_eq!(SidebarPin::load(&flag), SidebarPin::Auto);
    }

    // Given content widths either side of both tier thresholds
    // When the tier is derived
    // Then 639px is Compact, 640px Regular, 899px Regular, 900px Wide.
    #[test]
    fn tier_boundaries_at_640_and_900_content_px() {
        assert_eq!(LayoutTier::from_content_width(639.0), LayoutTier::Compact);
        assert_eq!(LayoutTier::from_content_width(640.0), LayoutTier::Regular);
        assert_eq!(LayoutTier::from_content_width(899.0), LayoutTier::Regular);
        assert_eq!(LayoutTier::from_content_width(900.0), LayoutTier::Wide);
        assert_eq!(LayoutTier::from_content_width(0.0), LayoutTier::Compact);
    }

    // Given the auto sidebar step at a 900px window
    // When the tier is resolved either side of the step
    // Then the content width steps 819 → 648 and both sides are
    // Regular (the sidebar expansion must not flip the tier band).
    #[test]
    fn tier_stays_regular_across_the_900px_sidebar_step() {
        let (mode_before, tier_before) = LayoutTier::resolve(899.0, SidebarPin::Auto);
        let (mode_after, tier_after) = LayoutTier::resolve(900.0, SidebarPin::Auto);
        assert_eq!(mode_before, SidebarMode::Icons);
        assert_eq!(mode_after, SidebarMode::Full);
        assert_eq!(
            LayoutTier::content_width_px(899.0, SidebarMode::Icons),
            819.0
        );
        assert_eq!(
            LayoutTier::content_width_px(900.0, SidebarMode::Full),
            648.0
        );
        assert_eq!(tier_before, LayoutTier::Regular);
        assert_eq!(tier_after, LayoutTier::Regular);
    }

    // Given the launch size and the minimum size
    // When the layout is resolved with no pin
    // Then 1000x720 launches Regular + Full, and a 320px window is
    // Compact + Icons with a 240px content column.
    #[test]
    fn launch_and_minimum_sizes_resolve_as_specified() {
        assert_eq!(
            LayoutTier::resolve(1000.0, SidebarPin::Auto),
            (SidebarMode::Full, LayoutTier::Regular)
        );
        assert_eq!(
            LayoutTier::resolve(320.0, SidebarPin::Auto),
            (SidebarMode::Icons, LayoutTier::Compact)
        );
        assert_eq!(
            LayoutTier::content_width_px(320.0, SidebarMode::Icons),
            240.0
        );
    }

    // Given no explicit theme choice
    // When the default preference is taken
    // Then it is FollowSystem, labelled "System".
    #[test]
    fn theme_preference_default_is_follow_system() {
        assert_eq!(ThemePreference::default(), ThemePreference::FollowSystem);
        assert_eq!(ThemePreference::FollowSystem.label(), "System");
        assert_eq!(ThemePreference::Dark.label(), "Dark");
        assert_eq!(ThemePreference::Light.label(), "Light");
    }

    // Given each preference and each system scheme
    // When the effective mode is resolved
    // Then FollowSystem tracks the system, Dark is always dark, and
    // Light is never dark.
    #[test]
    fn theme_preference_resolves_effective_dark_mode() {
        for system_dark in [true, false] {
            assert_eq!(
                ThemePreference::FollowSystem.is_dark(system_dark),
                system_dark
            );
            assert!(ThemePreference::Dark.is_dark(system_dark));
            assert!(!ThemePreference::Light.is_dark(system_dark));
        }
    }

    // Given the default preference
    // When next() is applied repeatedly
    // Then it cycles FollowSystem → Dark → Light → FollowSystem.
    #[test]
    fn theme_preference_next_cycles_through_all_three() {
        assert_eq!(ThemePreference::FollowSystem.next(), ThemePreference::Dark);
        assert_eq!(ThemePreference::Dark.next(), ThemePreference::Light);
        assert_eq!(ThemePreference::Light.next(), ThemePreference::FollowSystem);
        assert_eq!(
            ThemePreference::FollowSystem.next().next().next(),
            ThemePreference::FollowSystem
        );
    }

    // Given a pinned full sidebar in a minimum-size window
    // When the content width is derived
    // Then it floors at zero instead of going negative, and the tier
    // reads Compact.
    #[test]
    fn content_width_floors_at_zero() {
        assert_eq!(LayoutTier::content_width_px(200.0, SidebarMode::Full), 0.0);
        assert_eq!(
            LayoutTier::resolve(200.0, SidebarPin::Pinned(SidebarMode::Full)).1,
            LayoutTier::Compact
        );
    }
}
