use gpui::prelude::*;
use gpui::px;
use gpui::*;
use gpui_component::ActiveTheme;
use gpui_component::Sizable;
use gpui_component::h_flex;
use gpui_component::tab::{Tab, TabBar};

use crate::appshell::domain::LayoutTier;
use crate::appshell::domain::Tab as AppTab;
use crate::theme::*;

/// Top bar: page title + version chip on the left, session mode segmented
/// control on the right. The mode is detected from the process uid at
/// startup (`RenderMode::detect`), so both segments are disabled — the
/// control displays the detected mode, it does not switch it.
///
/// In Compact the version chip and the segmented control are hidden: at a
/// 320px window the content column is ≈240–272px and title + chip + tabs
/// cannot fit on one line without overflow.
pub struct Header {
    pub tab: AppTab,
    pub tier: LayoutTier,
    pub mode: SharedString,
}

impl RenderOnce for Header {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let is_admin = self.mode.as_ref() == "Admin";
        h_flex()
            .h(px(56.0))
            .px(sp::LG)
            .bg(surface(cx))
            .border_b_1()
            .border_color(border(cx))
            .justify_between()
            .items_center()
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::BOLD)
                            .text_color(text_primary(cx))
                            .child(self.tab.label()),
                    )
                    .when(!self.tier.is_compact(), |el| {
                        el.child(
                            div()
                                .text_xs()
                                .px(sp::XS)
                                .py(px(1.0))
                                .rounded(rad::sm())
                                .bg(accent(cx))
                                .text_color(cx.theme().accent_foreground)
                                .child(format!("v{}", env!("CARGO_PKG_VERSION"))),
                        )
                    }),
            )
            .when(!self.tier.is_compact(), |el| {
                el.child(
                    TabBar::new("session-mode-tabs")
                        .segmented()
                        .small()
                        .selected_index(if is_admin { 0 } else { 1 })
                        .children([
                            Tab::new().label("Admin").disabled(true),
                            Tab::new().label("User").disabled(true),
                        ]),
                )
            })
    }
}
