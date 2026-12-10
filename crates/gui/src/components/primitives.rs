//! Primitive components — card, stat_card, section_title, loading_state.
//! Every screen uses these; they are the lowest-level visual building blocks.
//!
//! Cards are kit `GroupBox`es (fill variant) so surfaces, borders, and
//! radius come from the active theme instead of hand-rolled divs.

use gpui::SharedString;
use gpui::prelude::*;
use gpui::px;
use gpui::{AnyElement, App, FontWeight, Hsla, Window, div};
use gpui_component::ActiveTheme;
use gpui_component::group_box::{GroupBox, GroupBoxVariants};
use gpui_component::h_flex;
use gpui_component::v_flex;

use crate::theme::*;

/// Padded card panel with optional title header.
/// `title` = `None` renders a filled container (good for chart holders).
pub struct Card {
    pub title: Option<SharedString>,
    pub children: Vec<AnyElement>,
}

impl RenderOnce for Card {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut box_ = GroupBox::new().fill();
        if let Some(t) = self.title {
            box_ = box_.title(
                SectionTitle { title: t }
                    .render(window, cx)
                    .into_any_element(),
            );
        }
        box_.children(self.children)
    }
}

/// KPI stat card — label + value with optional colored dot.
pub struct StatCard {
    pub value: SharedString,
    pub label: SharedString,
    pub dot_color: Option<Hsla>,
}

impl RenderOnce for StatCard {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        div().flex_1().child(GroupBox::new().fill().children(vec![
                h_flex()
                    .items_center()
                    .gap_2()
                    .when_some(self.dot_color, |el, c| {
                        el.child(div().size(px(8.0)).rounded(rad::full()).bg(c))
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(text_muted(cx))
                            .child(self.label.to_string()),
                    )
                    .into_any_element(),
                div()
                    .text_2xl()
                    .font_weight(FontWeight::BOLD)
                    .text_color(text_primary(cx))
                    .child(self.value.to_string())
                    .into_any_element(),
            ]))
    }
}

/// Centered "Loading..." placeholder shown while a screen has no VM yet.
pub struct LoadingState;

impl RenderOnce for LoadingState {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        v_flex()
            .h_full()
            .items_center()
            .justify_center()
            .gap_2()
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted)
                    .child("Loading..."),
            )
    }
}

/// Section title text used as card headers.
pub struct SectionTitle {
    pub title: SharedString,
}

impl RenderOnce for SectionTitle {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        div()
            .text_sm()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(text_primary(cx))
            .child(self.title.to_string())
    }
}
