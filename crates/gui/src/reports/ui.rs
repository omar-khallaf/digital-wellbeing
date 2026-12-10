//! Reports gpui rendering — all render logic, no D-Bus/data access.
//! Consumes `ReportsViewModel` from `domain.rs` built by `data.rs`.
//! Chart rendering reuses shared components from `crate::chart`.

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
    self as cmp, Card, RepAppsDelegate, RepDomainsDelegate, RepTitlesDelegate, TimeRangeSelector,
    format_duration,
};
use crate::dashboard::DayTimelineRow;
use crate::theme::{self, rad, sp};

use super::domain::{DailyBar, ReportsViewModel};

type PresetHandler = Box<dyn Fn(wellbeing_core::DateRange, &mut gpui::App)>;

/// Bundled options for the date-range selector to keep argument count ≤ 7.
pub struct DateRangeOptions {
    pub show_custom: bool,
    pub date_picker: Option<Entity<gpui_component::date_picker::DatePickerState>>,
    pub apply_enabled: bool,
    pub on_preset: PresetHandler,
    pub on_toggle_custom: Box<dyn Fn(&mut gpui::App)>,
    pub on_apply_custom: Box<dyn Fn(&mut gpui::App)>,
}

/// Rendered reports view — owns all data needed for rendering.
pub struct ReportsView {
    pub vm: Arc<ReportsViewModel>,
    pub apps_list: Entity<ListState<RepAppsDelegate>>,
    pub domains_list: Entity<ListState<RepDomainsDelegate>>,
    pub titles_list: Entity<ListState<RepTitlesDelegate>>,
    pub daily_bar_view: Entity<DailyBarChartView<DailyBar>>,
    pub date_opts: DateRangeOptions,
}

impl RenderOnce for ReportsView {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        v_flex()
            .gap_4()
            .child(
                // Selector rows first (presets, then the custom picker row
                // when active); the range pill + totals get their own
                // baseline row below, so the picker row can never collide
                // with them at narrow widths.
                v_flex()
                    .gap_2()
                    .child(
                        RenderOnce::render(
                            TimeRangeSelector {
                                selected: self.vm.date_range,
                                show_custom: self.date_opts.show_custom,
                                date_picker: self.date_opts.date_picker,
                                apply_enabled: self.date_opts.apply_enabled,
                                on_change: std::sync::Arc::from(self.date_opts.on_preset),
                                on_toggle_custom: std::sync::Arc::from(
                                    self.date_opts.on_toggle_custom,
                                ),
                                on_apply_custom: std::sync::Arc::from(
                                    self.date_opts.on_apply_custom,
                                ),
                            },
                            window,
                            cx,
                        )
                        .into_any_element(),
                    )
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
                        children: vec![self.daily_bar_view.clone().into_any_element()],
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
                        children: vec![
                            v_flex()
                                .gap_2()
                                .children(
                                    self.vm
                                        .day_timelines
                                        .iter()
                                        .map(|tl| {
                                            RenderOnce::render(
                                                DayTimelineRow {
                                                    timeline: tl.clone(),
                                                },
                                                window,
                                                cx,
                                            )
                                            .into_any_element()
                                        })
                                        .collect::<Vec<_>>(),
                                )
                                .into_any_element(),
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
                        title: Some("All Apps".into()),
                        children: vec![
                            div()
                                .relative()
                                .h(px(280.0))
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
            )
            .child(
                RenderOnce::render(
                    Card {
                        title: Some("All Domains".into()),
                        children: vec![
                            div()
                                .relative()
                                .h(px(280.0))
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
            )
            .child(
                RenderOnce::render(
                    Card {
                        title: Some("All Titles".into()),
                        children: vec![
                            div()
                                .relative()
                                .h(px(280.0))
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
            )
            .child(
                h_flex()
                    .gap_2()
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

/// List + chart entities for the reports screen, bundled to keep
/// `render_reports_view` argument count within limits.
pub struct ReportsEntities {
    pub apps_list: Entity<ListState<RepAppsDelegate>>,
    pub domains_list: Entity<ListState<RepDomainsDelegate>>,
    pub titles_list: Entity<ListState<RepTitlesDelegate>>,
    pub daily_bar_view: Entity<DailyBarChartView<DailyBar>>,
}

pub fn render_reports_view(
    window: &mut Window,
    cx: &mut App,
    vm: &Arc<ReportsViewModel>,
    entities: &ReportsEntities,
    date_opts: DateRangeOptions,
) -> impl IntoElement {
    RenderOnce::render(
        ReportsView {
            vm: vm.clone(),
            apps_list: entities.apps_list.clone(),
            domains_list: entities.domains_list.clone(),
            titles_list: entities.titles_list.clone(),
            daily_bar_view: entities.daily_bar_view.clone(),
            date_opts,
        },
        window,
        cx,
    )
}
