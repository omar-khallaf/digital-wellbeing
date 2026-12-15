//! App entity — the top-level GPUI shell view that owns tab state
//! and embeds the three per-screen entities (dashboard, reports,
//! policies), each of which owns its VM, lists, inputs, and receiver.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use gpui::prelude::*;
use gpui::*;
use gpui_component::theme::{Theme, ThemeMode};

use super::domain::{AppState, LayoutTier, SidebarMode, SidebarPin, Tab, ThemePreference};
use crate::dashboard;
use crate::policies;
use crate::reports;

/// Top-level app shell — routing and status chrome only.
pub struct App {
    pub(crate) active_tab: Tab,
    pub(crate) state: Arc<AppState>,
    /// Dashboard screen entity (owns its VM, lists, charts, receiver).
    /// Shell embeds it as a child element; never updates it from render.
    pub(crate) dashboard: Entity<dashboard::DashboardScreen>,
    /// Reports screen entity (owns its VM, lists, daily-bar chart, date
    /// picker, selected-range handle, refresh sender, receiver).
    /// Shell embeds it as a child element; tab activation reaches it
    /// only through its `request_refresh` method, never render.
    pub(crate) reports: Entity<reports::ReportsScreen>,
    /// Policies screen entity (owns its VM, list, editor state and
    /// inputs, repository, refresh sender, receiver).
    /// Shell embeds it as a child element; tab activation reaches it
    /// only through its `request_refresh` method, never render.
    pub(crate) policies: Entity<policies::PoliciesScreen>,
    /// Shell copy of the dashboard bridge flag, kept fresh by observing
    /// the dashboard entity (sidebar footer only — repaint scoped to
    /// the shell, and only when the flag actually flips).
    pub(crate) bridge_connected: bool,
    pub(crate) theme_preference: ThemePreference,
    /// Latest system color-scheme, kept current even while a Dark/Light
    /// preference pins the applied theme (so cycling back to
    /// `FollowSystem` resolves from the current scheme).
    pub(crate) system_is_dark: bool,
    _dashboard_sub: gpui::Subscription,
    _appearance_sub: gpui::Subscription,
    /// Broadcast sender to trigger the dashboard background flow refresh
    /// (activation catch-up on tab switch).
    pub(crate) dash_refresh_tx: Option<tokio::sync::broadcast::Sender<()>>,
}

impl App {
    pub fn new(
        state: Arc<AppState>,
        dashboard: Entity<dashboard::DashboardScreen>,
        reports: Entity<reports::ReportsScreen>,
        policies: Entity<policies::PoliciesScreen>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        // Keep the shell's bridge flag fresh without taking dashboard
        // traffic: observe the screen entity, notify the shell only
        // when the flag flips.
        let _dashboard_sub = cx.observe(
            &dashboard,
            |this: &mut App,
             dash: Entity<dashboard::DashboardScreen>,
             cx: &mut Context<'_, App>| {
                let connected = dash.read(cx).bridge_connected();
                if connected != this.bridge_connected {
                    this.bridge_connected = connected;
                    cx.notify();
                }
            },
        );
        let bridge_connected = dashboard.read(cx).bridge_connected();
        let system_is_dark = ThemeMode::from(window.appearance()).is_dark();
        // gpui-platform-linux subscribes to the xdg-desktop-portal
        // Settings D-Bus interface (org.freedesktop.appearance
        // color-scheme) and publishes it as window appearance;
        // observing it here is the app's D-Bus subscription point —
        // do not add a second portal listener.
        let _appearance_sub = cx.observe_window_appearance(window, |this, window, cx| {
            this.system_is_dark = ThemeMode::from(window.appearance()).is_dark();
            this.apply_theme_preference(window, cx);
        });
        Self {
            active_tab: Tab::Dashboard,
            state,
            dashboard,
            reports,
            policies,
            bridge_connected,
            theme_preference: ThemePreference::default(),
            system_is_dark,
            _dashboard_sub,
            _appearance_sub,
            dash_refresh_tx: None,
        }
    }

    pub fn switch_tab(&mut self, tab: Tab, cx: &mut Context<'_, Self>) {
        self.active_tab = tab;
        // Publish the active screen for the background flows (they
        // defer fetches while hidden), then nudge the newly-active
        // screen's flow: it performs a catch-up fetch only if it
        // marked itself dirty (or never loaded) while hidden.
        self.state.active_tab.store(tab.code(), Ordering::Relaxed);
        match tab {
            Tab::Dashboard => {
                if let Some(tx) = &self.dash_refresh_tx {
                    let _ = tx.send(());
                }
            }
            // Reports and policies own their refresh senders;
            // activation catch-up goes through the screen entities
            // (event handler, never render).
            Tab::Reports => {
                self.reports
                    .update(cx, |screen, _cx| screen.request_refresh());
            }
            Tab::Policies => {
                self.policies
                    .update(cx, |screen, _cx| screen.request_refresh());
            }
        }
        cx.notify();
    }

    /// Current sidebar pin (read fresh from the shared flag).
    pub(crate) fn sidebar_pin(&self) -> SidebarPin {
        SidebarPin::load(&self.state.sidebar_pin)
    }

    /// `(effective sidebar mode, layout tier)` for a window width —
    /// derived fresh, never stored.
    pub(crate) fn layout_at(&self, window_width_px: f32) -> (SidebarMode, LayoutTier) {
        LayoutTier::resolve(window_width_px, self.sidebar_pin())
    }

    /// Sidebar toggle click (event handler, never render): pin to the
    /// opposite of the mode effective at `window_width_px`, then repaint
    /// the shell once. Child screens re-derive their tier from the same
    /// shared flag on the next frame.
    pub fn toggle_sidebar_pin(&mut self, window_width_px: f32, cx: &mut Context<'_, Self>) {
        self.sidebar_pin()
            .toggled(window_width_px)
            .store(&self.state.sidebar_pin);
        cx.notify();
    }

    /// Apply the effective mode for the current preference and system
    /// scheme. When the preference pins Dark/Light the resolved mode
    /// is independent of `system_is_dark`, so a system change records
    /// the new scheme without changing the applied theme. No-op when
    /// the applied theme already matches (appearance callbacks also
    /// fire for Wayland decoration events).
    fn apply_theme_preference(&self, window: &mut Window, cx: &mut gpui::App) {
        let desired_dark = self.theme_preference.is_dark(self.system_is_dark);
        if desired_dark != Theme::global(cx).is_dark() {
            let mode = if desired_dark {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            };
            Theme::change(mode, Some(window), cx);
        }
    }

    /// Sidebar theme click (event handler, never render): advance the
    /// preference (System → Dark → Light) and apply the effective mode.
    pub fn cycle_theme(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.theme_preference = self.theme_preference.next();
        self.apply_theme_preference(window, cx);
        cx.notify();
    }

    pub fn set_dash_refresh_tx(&mut self, tx: tokio::sync::broadcast::Sender<()>) {
        self.dash_refresh_tx = Some(tx);
    }

    pub(crate) fn mode_label(&self) -> &'static str {
        match self.state.mode {
            super::domain::RenderMode::Admin => "Admin",
            super::domain::RenderMode::User => "User",
        }
    }

    pub(crate) fn connection_status_label(&self) -> String {
        match self.state.connection_status.try_read().ok() {
            Some(status) => match &*status {
                crate::dbus::ConnectionStatus::Connected(crate::dbus::BusType::System) => {
                    "Connected (System)".into()
                }
                crate::dbus::ConnectionStatus::Connected(crate::dbus::BusType::Session) => {
                    "Connected (Session)".into()
                }
                crate::dbus::ConnectionStatus::Disconnected => "Disconnected".into(),
            },
            None => "Unknown".into(),
        }
    }

    /// Bridge status for the sidebar footer, from the shell's observed
    /// copy of the dashboard flag. The flag is kept current by
    /// dashboard fetches and by `BridgeStatusChanged` signals, which
    /// patch it even while the Dashboard screen is hidden; it can
    /// only lag while the daemon subscription itself is down, until
    /// the reconnect fetch.
    pub(crate) fn bridge_status_label(&self) -> (&'static str, bool) {
        if self.bridge_connected {
            ("Bridge connected", true)
        } else {
            ("Bridge not connected", false)
        }
    }
}
