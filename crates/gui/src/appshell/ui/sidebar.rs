use gpui::prelude::*;
use gpui::px;
use gpui::*;
use gpui_component::ActiveTheme;
use gpui_component::IconName;
use gpui_component::Sizable;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::sidebar::{
    Sidebar as KitSidebar, SidebarFooter, SidebarGroup, SidebarHeader, SidebarMenu, SidebarMenuItem,
};
use gpui_component::theme::Theme;
use gpui_component::{h_flex, v_flex};

use crate::appshell::data::App;
use crate::appshell::domain::Tab;
use crate::theme::*;

/// App navigation sidebar built on the kit `Sidebar` (pinned rev `38686fc`):
/// header slot carries the brand, menu items carry icon + active state,
/// footer slot carries daemon/bridge status and the theme toggle.
///
/// The kit `Badge` dot is an absolutely-positioned overlay anchored to a
/// child element, so it cannot stand alone as a status dot; footer status
/// rows use plain token-colored dots instead.
pub struct Sidebar {
    pub active: Tab,
    pub conn_label: SharedString,
    pub bridge_label: SharedString,
    pub bridge_connected: bool,
    pub entity: Entity<App>,
}

fn tab_icon(tab: Tab) -> IconName {
    match tab {
        Tab::Dashboard => IconName::LayoutDashboard,
        Tab::Policies => IconName::EyeOff,
        Tab::Reports => IconName::ChartPie,
    }
}

fn status_row(cx: &mut gpui::App, connected: bool, label: &str) -> AnyElement {
    h_flex()
        .gap_2()
        .items_center()
        .child(div().size(px(8.0)).rounded(rad::full()).bg(if connected {
            success(cx)
        } else {
            danger(cx)
        }))
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().sidebar_foreground)
                .child(label.to_string()),
        )
        .into_any_element()
}

impl RenderOnce for Sidebar {
    fn render(self, _: &mut Window, cx: &mut gpui::App) -> impl IntoElement {
        let menu = SidebarMenu::new().children(Tab::all().iter().map(|tab| {
            let entity = self.entity.clone();
            let tab = *tab;
            SidebarMenuItem::new(tab.label())
                .id(format!("nav-{}", tab as u8))
                .icon(tab_icon(tab))
                .active(tab == self.active)
                .on_click(move |_, _window, app| {
                    entity.update(app, |this, cx| this.switch_tab(tab, cx));
                })
        }));

        let daemon_connected = self.conn_label.starts_with("Connected");
        let bridge_connected = self.bridge_connected;

        KitSidebar::new("app-sidebar")
            .w(px(220.0))
            .header(
                SidebarHeader::new().child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .size(px(22.0))
                                .rounded(rad::sm())
                                .bg(accent(cx))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(cx.theme().accent_foreground)
                                .text_sm()
                                .font_weight(FontWeight::BOLD)
                                .child("DW"),
                        )
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::BOLD)
                                .text_color(cx.theme().sidebar_foreground)
                                .child("Wellbeing"),
                        ),
                ),
            )
            .footer(
                SidebarFooter::new().child(
                    v_flex()
                        .w_full()
                        .gap_2()
                        .child(status_row(cx, daemon_connected, &self.conn_label))
                        .child(status_row(cx, bridge_connected, &self.bridge_label))
                        .child(
                            Button::new("theme-toggle")
                                .w_full()
                                .ghost()
                                .small()
                                .label(if Theme::global(cx).is_dark() {
                                    "\u{2600} Light"
                                } else {
                                    "\u{263E} Dark"
                                })
                                .on_click(|_, window, app| {
                                    let is_dark =
                                        { app.global::<gpui_component::theme::Theme>().is_dark() };
                                    let new_mode = if is_dark {
                                        gpui_component::theme::ThemeMode::Light
                                    } else {
                                        gpui_component::theme::ThemeMode::Dark
                                    };
                                    gpui_component::theme::Theme::change(
                                        new_mode,
                                        Some(window),
                                        app,
                                    );
                                }),
                        ),
                ),
            )
            .child(SidebarGroup::new("Navigation").child(menu))
    }
}
