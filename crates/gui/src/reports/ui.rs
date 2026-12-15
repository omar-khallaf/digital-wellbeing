//! Reports gpui rendering — all render logic, no D-Bus/data access.
//! Consumes `ReportsViewModel` from `domain.rs` built by `data.rs`.
//! Chart rendering reuses shared components from `crate::chart`.

mod range_selector;
mod screen;
mod timelines;

pub use screen::ReportsScreen;

use std::sync::Arc;

use gpui::prelude::*;
use gpui::px;
use gpui::*;
use gpui_component::ActiveTheme;
use gpui_component::button::Button;
use gpui_component::list::ListState;
use gpui_component::scroll::ScrollableMask;
use gpui_component::{h_flex, v_flex};

use crate::chart::DailyBarChartView;
use crate::components::{
    self as cmp, Card, RepAppsDelegate, RepDomainsDelegate, RepTitlesDelegate, format_duration,
};
use crate::theme::{self, rad, sp};

use super::domain::{DailyBar, ReportsViewModel};
use range_selector::RangeSelectorState;
use timelines::ReportsTimelineView;

/// Rendered reports view — stateless props for one render pass,
/// constructed by `ReportsScreen` (the owning entity) per render.
/// Interaction state lives on the `range_selector`/`timelines_view`
/// child entities, whose handlers notify only themselves.
pub struct ReportsView {
    pub tier: crate::appshell::LayoutTier,
    pub vm: Arc<ReportsViewModel>,
    pub apps_list: Entity<ListState<RepAppsDelegate>>,
    pub domains_list: Entity<ListState<RepDomainsDelegate>>,
    pub titles_list: Entity<ListState<RepTitlesDelegate>>,
    pub daily_bar_view: Entity<DailyBarChartView<DailyBar>>,
    pub range_selector: Entity<RangeSelectorState>,
    pub timelines_view: Entity<ReportsTimelineView>,
}

impl RenderOnce for ReportsView {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let tier = self.tier;
        let list_height = px(tier.list_height_px());

        // List cards are assembled once per render; Wide lays the first
        // two side by side (third full width), other tiers stack them.
        let list_cards: Vec<AnyElement> = vec![
            RenderOnce::render(
                Card {
                    title: Some("All Apps".into()),
                    children: vec![
                        div()
                            .relative()
                            .h(list_height)
                            .child(cmp::List::new(&self.apps_list))
                            .child(
                                ScrollableMask::new(
                                    Axis::Vertical,
                                    self.apps_list.read(cx).scroll_handle(),
                                )
                                .id("rep-apps-scroll-mask"),
                            )
                            .into_any_element(),
                    ],
                },
                window,
                cx,
            )
            .into_any_element(),
            RenderOnce::render(
                Card {
                    title: Some("All Domains".into()),
                    children: vec![
                        div()
                            .relative()
                            .h(list_height)
                            .child(cmp::List::new(&self.domains_list))
                            .child(
                                ScrollableMask::new(
                                    Axis::Vertical,
                                    self.domains_list.read(cx).scroll_handle(),
                                )
                                .id("rep-domains-scroll-mask"),
                            )
                            .into_any_element(),
                    ],
                },
                window,
                cx,
            )
            .into_any_element(),
            RenderOnce::render(
                Card {
                    title: Some("All Titles".into()),
                    children: vec![
                        div()
                            .relative()
                            .h(list_height)
                            .child(cmp::List::new(&self.titles_list))
                            .child(
                                ScrollableMask::new(
                                    Axis::Vertical,
                                    self.titles_list.read(cx).scroll_handle(),
                                )
                                .id("rep-titles-scroll-mask"),
                            )
                            .into_any_element(),
                    ],
                },
                window,
                cx,
            )
            .into_any_element(),
        ];
        let lists: Vec<AnyElement> = if tier.is_wide() {
            cmp::two_up(list_cards)
        } else {
            list_cards
        };

        v_flex()
            .gap_4()
            .child(
                // Selector rows first (presets, then the custom picker row
                // when active); the range pill + totals get their own
                // baseline row below, so the picker row can never collide
                // with them at narrow widths.
                v_flex()
                    .gap_2()
                    .child(self.range_selector.clone().into_any_element())
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .flex_wrap()
                            .child(
                                div()
                                    .text_xs()
                                    .px(sp::XS)
                                    .py(px(2.0))
                                    .rounded(rad::sm())
                                    .bg(theme::accent(cx))
                                    .text_color(cx.theme().accent_foreground)
                                    .child(format!(
                                        "{} \u{2013} {}",
                                        self.vm.date_range.start.format("%b %d"),
                                        self.vm.date_range.end.format("%b %d, %Y"),
                                    )),
                            )
                            .child(div().text_xs().text_color(theme::chart_text(cx)).child(
                                format!(
                                    "Total {} \u{B7} Top app {}",
                                    format_duration(self.vm.total_millis),
                                    self.vm.top_app
                                ),
                            )),
                    ),
            )
            .child(
                RenderOnce::render(
                    Card {
                        title: Some("Daily Screen Time".into()),
                        children: vec![
                            // Definite tier height in the plot branches,
                            // so the chart subtree is cached until its
                            // entity notifies (data or hover) or its
                            // bounds change. The empty-data branch renders
                            // a content-height EmptyState, so it stays
                            // uncached (measured height, as before).
                            if self.vm.bar_chart.is_empty() {
                                self.daily_bar_view.clone().into_any_element()
                            } else {
                                self.daily_bar_view
                                    .clone()
                                    .cached(
                                        StyleRefinement::default()
                                            .w_full()
                                            .h(px(tier.daily_bar_height_px())),
                                    )
                                    .into_any_element()
                            },
                        ],
                    },
                    window,
                    cx,
                )
                .into_any_element(),
            )
            .child(
                RenderOnce::render(
                    Card {
                        title: Some("Day Timeline".into()),
                        children: vec![self.timelines_view.clone().into_any_element()],
                    },
                    window,
                    cx,
                )
                .into_any_element(),
            )
            .children(lists)
            .child(
                h_flex()
                    .gap_2()
                    .when(tier.is_compact(), |el| el.flex_wrap())
                    .child(
                        Button::new("export-csv")
                            .label("Export CSV")
                            .on_click(|_, _, _| {
                                tracing::info!(
                                    "reports: export CSV requested (serialized from cache)"
                                );
                            }),
                    )
                    .child(
                        Button::new("export-json")
                            .label("Export JSON")
                            .on_click(|_, _, _| {
                                tracing::info!(
                                    "reports: export JSON requested (serialized from cache)"
                                );
                            }),
                    ),
            )
    }
}
