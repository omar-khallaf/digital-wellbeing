use gpui::prelude::*;
use gpui::px;
use gpui::*;
use gpui_component::ActiveTheme;
use gpui_component::Sizable;
use gpui_component::button::{Button, ButtonCustomVariant, ButtonVariants};
use gpui_component::sidebar::{
    Sidebar as KitSidebar, SidebarCollapsible, SidebarGroup, SidebarHeader, SidebarMenu,
    SidebarMenuItem,
};
use gpui_component::theme::Theme;
use gpui_component::{Icon, IconName};
use gpui_component::{h_flex, v_flex};

use crate::appshell::data::App;
use crate::appshell::domain::{SidebarMode, Tab};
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
    /// Effective mode for this render, derived by the shell from the
    /// viewport width and pin; caller-owned header/footer content
    /// adapts to it (brand icon-only, status dots, icon theme toggle).
    pub mode: SidebarMode,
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

/// Footer rows share one alignment grid in both modes: left-aligned on
/// the common footer inset when expanded, centered on the rail axis
/// when collapsed. Expanded toggle buttons take the full footer width
/// with a left-aligned child row inside (the kit Button centers its
/// label/icon content, and its content-style hook is crate-private),
/// zero horizontal padding so icon+label sit on the same inset as the
/// status dots.
///
/// Hover uses the kit sidebar-accent token at full opacity: the kit
/// ghost hover paints the accent at 50% in dark mode, which over the
/// dark sidebar background is nearly the sidebar color itself.
fn sidebar_hover_variant(cx: &mut gpui::App) -> ButtonCustomVariant {
    let theme = cx.theme();
    ButtonCustomVariant::new(cx)
        .foreground(theme.sidebar_foreground)
        .hover_foreground(theme.sidebar_accent_foreground)
        .hover(theme.sidebar_accent)
        .active(theme.sidebar_accent)
}
fn status_row(
    cx: &mut gpui::App,
    connected: bool,
    label: &str,
    show_label: bool,
    centered: bool,
) -> AnyElement {
    h_flex()
        .w_full()
        .gap_2()
        .items_center()
        .when(centered, |el| el.justify_center())
        .child(div().size(px(8.0)).rounded(rad::full()).bg(if connected {
            success(cx)
        } else {
            danger(cx)
        }))
        .when(show_label, |el| {
            el.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().sidebar_foreground)
                    .child(label.to_string()),
            )
        })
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
        let icons = self.mode.is_icons();
        let show_labels = !icons;
        let toggle_entity = self.entity.clone();

        KitSidebar::new("app-sidebar")
            .collapsible(SidebarCollapsible::Icon)
            .collapsed(icons)
            .w(px(self.mode.width_px()))
            .header(
                SidebarHeader::new().child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap_2()
                        .when(icons, |el| el.justify_center())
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
                        .when(show_labels, |el| {
                            el.child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(cx.theme().sidebar_foreground)
                                    .child("Wellbeing"),
                            )
                        }),
                ),
            )
            .footer(
                // Plain padded container, not kit `SidebarFooter`: its
                // render hardcodes a container-level hover background
                // over the whole footer (kit sidebar/footer.rs), with
                // no opt-out. Hover belongs to the buttons only.
                v_flex()
                    .p_2()
                    .w_full()
                    .gap_2()
                    .child(status_row(
                        cx,
                        daemon_connected,
                        &self.conn_label,
                        show_labels,
                        icons,
                    ))
                    .child(status_row(
                        cx,
                        bridge_connected,
                        &self.bridge_label,
                        show_labels,
                        icons,
                    ))
                    .child({
                        // Kit `SidebarToggleButton` wraps a ghost small
                        // `Button` but exposes no width/style API, so the
                        // full-width expanded row is built from that same
                        // kit Button directly.
                        let collapse_button = Button::new("collapse")
                            .custom(sidebar_hover_variant(cx))
                            .small();
                        let collapse_button = if icons {
                            collapse_button
                                .icon(Icon::new(IconName::PanelLeftOpen).size_4())
                                .accessibility_label("Expand sidebar")
                        } else {
                            collapse_button
                                .w_full()
                                .px_0()
                                .accessibility_label("Collapse sidebar")
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .child(Icon::new(IconName::PanelLeftClose).size_4()),
                                )
                        };
                        let collapse_button = collapse_button.on_click(move |_, window, app| {
                            let width = window.viewport_size().width.as_f32();
                            toggle_entity
                                .update(app, |this, cx| this.toggle_sidebar_pin(width, cx));
                        });
                        h_flex()
                            .w_full()
                            .when(icons, |el| el.justify_center())
                            .child(collapse_button)
                            .into_any_element()
                    })
                    .child({
                        let is_dark = Theme::global(cx).is_dark();
                        let theme_icon = if is_dark {
                            IconName::Sun
                        } else {
                            IconName::Moon
                        };
                        let theme_button = Button::new("theme-toggle")
                            .custom(sidebar_hover_variant(cx))
                            .small();
                        let theme_button = if icons {
                            theme_button
                                .icon(Icon::new(theme_icon).size_4())
                                .accessibility_label(if is_dark {
                                    "Switch to light theme"
                                } else {
                                    "Switch to dark theme"
                                })
                        } else {
                            theme_button
                                .w_full()
                                .px_0()
                                .accessibility_label(if is_dark {
                                    "Switch to light theme"
                                } else {
                                    "Switch to dark theme"
                                })
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_center()
                                        .gap_2()
                                        .child(Icon::new(theme_icon).size_4())
                                        .child(div().text_sm().child(if is_dark {
                                            "Light"
                                        } else {
                                            "Dark"
                                        })),
                                )
                        };
                        let theme_button = theme_button.on_click(|_, window, app| {
                            let is_dark =
                                { app.global::<gpui_component::theme::Theme>().is_dark() };
                            let new_mode = if is_dark {
                                gpui_component::theme::ThemeMode::Light
                            } else {
                                gpui_component::theme::ThemeMode::Dark
                            };
                            gpui_component::theme::Theme::change(new_mode, Some(window), app);
                        });
                        h_flex()
                            .w_full()
                            .when(icons, |el| el.justify_center())
                            .child(theme_button)
                            .into_any_element()
                    }),
            )
            .child(SidebarGroup::new("Navigation").child(menu))
    }
}
