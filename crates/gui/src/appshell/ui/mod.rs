//! App shell rendering — sidebar navigation, header, content routing, and
//! empty/loading states.
//!
//! The responsive layout (sidebar mode + tier) is derived fresh in render
//! from `window.viewport_size()` and the shared sidebar-pin flag; no tier
//! state is stored and no resize listener or render-time notify exists.

mod content_area;
mod header;
mod sidebar;

use self::header::Header;
use self::sidebar::Sidebar;

use gpui::prelude::*;
use gpui::px;
use gpui::*;
use gpui_component::ActiveTheme;
use gpui_component::{h_flex, v_flex};

use super::data::App;

impl Render for App {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let mode = self.mode_label();
        let active = self.active_tab;
        let entity = cx.entity();
        let (bridge_label, bridge_connected) = self.bridge_status_label();
        let (sidebar_mode, tier) = self.layout_at(window.viewport_size().width.as_f32());

        h_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(RenderOnce::render(
                Sidebar {
                    active,
                    mode: sidebar_mode,
                    conn_label: self.connection_status_label().into(),
                    bridge_label: bridge_label.into(),
                    bridge_connected,
                    theme_preference: self.theme_preference,
                    entity: entity.clone(),
                },
                window,
                cx,
            ))
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .min_w(px(0.0))
                    .child(RenderOnce::render(
                        Header {
                            tab: active,
                            tier,
                            mode: mode.into(),
                        },
                        window,
                        cx,
                    ))
                    .child(self.content_area(window, cx, active, tier)),
            )
    }
}
