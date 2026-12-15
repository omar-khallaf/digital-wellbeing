//! Reports gpui rendering — all render logic, no D-Bus/data access.
//! Consumes `ReportsViewModel` from `domain.rs` built by `data.rs`.
//! Chart rendering reuses shared components from `crate::chart`.

mod screen;

pub use screen::ReportsScreen;

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::px;
use gpui::*;
use gpui_component::ActiveTheme;
use gpui_component::button::Button;
use gpui_component::date_picker::DatePickerState;
use gpui_component::list::ListState;
use gpui_component::scroll::ScrollableMask;
use gpui_component::{h_flex, v_flex};
use wellbeing_core::DateRange;

use crate::chart::DailyBarChartView;
use crate::components::{
    self as cmp, Card, RepAppsDelegate, RepDomainsDelegate, RepTitlesDelegate, TimeRangeSelector,
    format_duration,
};
use crate::dashboard::IntervalSelection;
use crate::dashboard::{
    BlockKeyHandler, BlockLeaveHandler, DayTimelineRow, TimelineTrackInteraction, TrackBoundsCell,
    new_track_bounds_cell,
};
use crate::theme::{self, rad, sp};

use super::domain::{DailyBar, ReportsViewModel};

/// Rendered reports view — stateless props for one render pass,
/// constructed by `ReportsScreen` (the owning entity) per render.
/// Date-range clicks reach the screen through `screen` (a weak handle);
/// the selector keeps its generic callback shape.
pub struct ReportsView {
    pub tier: crate::appshell::LayoutTier,
    pub vm: Arc<ReportsViewModel>,
    pub apps_list: Entity<ListState<RepAppsDelegate>>,
    pub domains_list: Entity<ListState<RepDomainsDelegate>>,
    pub titles_list: Entity<ListState<RepTitlesDelegate>>,
    pub daily_bar_view: Entity<DailyBarChartView<DailyBar>>,
    pub date_picker: Entity<DatePickerState>,
    pub show_custom: bool,
    pub apply_enabled: bool,
    pub screen: WeakEntity<ReportsScreen>,
    pub selection: IntervalSelection,
    pub track_bounds: Rc<HashMap<chrono::NaiveDate, TrackBoundsCell>>,
    pub track_focus: Rc<HashMap<chrono::NaiveDate, FocusHandle>>,
    pub track_ids: Rc<HashMap<chrono::NaiveDate, SharedString>>,
    pub track_focus_fallback: FocusHandle,
}

impl RenderOnce for ReportsView {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        // Click handlers are events, not render: upgrade the weak
        // screen handle and mutate the owning entity there.
        let preset_screen = self.screen.clone();
        let on_preset = move |range: DateRange, app: &mut App| {
            if let Some(screen) = preset_screen.upgrade() {
                screen.update(app, |screen, cx| screen.select_preset(range, cx));
            }
        };
        let toggle_screen = self.screen.clone();
        let on_toggle_custom = move |app: &mut App| {
            if let Some(screen) = toggle_screen.upgrade() {
                screen.update(app, |screen, cx| screen.toggle_custom(cx));
            }
        };
        let apply_screen = self.screen.clone();
        let on_apply_custom = move |app: &mut App| {
            if let Some(screen) = apply_screen.upgrade() {
                screen.update(app, |screen, cx| screen.apply_custom_range(cx));
            }
        };

        // Timeline row handlers capture only the screen weak handle,
        // so one shared set is built per render and cloned per row
        // (up to 90) instead of allocating fresh closures per row.
        let timeline_hover_screen = self.screen.clone();
        let on_timeline_hover: BlockKeyHandler = Arc::new(move |key, app| {
            if let Some(screen) = timeline_hover_screen.upgrade() {
                screen.update(app, |screen, cx| screen.set_timeline_preview(key, cx));
            }
        });
        let timeline_leave_screen = self.screen.clone();
        let on_timeline_leave: BlockLeaveHandler = Arc::new(move |date, app| {
            if let Some(screen) = timeline_leave_screen.upgrade() {
                screen.update(app, |screen, cx| screen.leave_timeline(date, cx));
            }
        });
        let timeline_press_screen = self.screen.clone();
        let on_timeline_press: BlockKeyHandler = Arc::new(move |key, app| {
            if let Some(screen) = timeline_press_screen.upgrade() {
                screen.update(app, |screen, cx| screen.press_timeline_block(key, cx));
            }
        });
        let timeline_escape_screen = self.screen.clone();
        let on_timeline_escape: Arc<dyn Fn(&mut App)> = Arc::new(move |app| {
            if let Some(screen) = timeline_escape_screen.upgrade() {
                screen.update(app, |screen, cx| screen.clear_timeline_pin(cx));
            }
        });

        // Hoisted once: only the row whose date matches the active key
        // clones it; DayTimelineRow's track render ignores foreign-date
        // keys (date filter in dashboard/ui/charts.rs), so non-matching
        // rows receive the same `None` they would have filtered to.
        let active = self.selection.active();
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
                    .child(
                        RenderOnce::render(
                            TimeRangeSelector {
                                selected: self.vm.date_range,
                                show_custom: self.show_custom,
                                date_picker: Some(self.date_picker.clone()),
                                apply_enabled: self.apply_enabled,
                                on_change: Arc::new(on_preset),
                                on_toggle_custom: Arc::new(on_toggle_custom),
                                on_apply_custom: Arc::new(on_apply_custom),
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
                                    // Storage is ascending; presentation is newest-first.
                                    self.vm
                                        .day_timelines
                                        .iter()
                                        .rev()
                                        .map(|tl| {
                                            // Per-row timeline events reach
                                            // the screen through the weak
                                            // handle, mutated inside handlers;
                                            // the handler Arcs are built once
                                            // per render above and cloned here.
                                            RenderOnce::render(
                                                DayTimelineRow {
                                                    timeline: tl.clone(),
                                                    active: active
                                                        .filter(|key| key.date == tl.date)
                                                        .cloned(),
                                                    interaction: TimelineTrackInteraction {
                                                        element_id: self
                                                            .track_ids
                                                            .get(&tl.date)
                                                            .cloned()
                                                            .unwrap_or_else(|| {
                                                                format!(
                                                                    "timeline-track-reports-{}",
                                                                    tl.date
                                                                )
                                                                .into()
                                                            }),
                                                        bounds: self
                                                            .track_bounds
                                                            .get(&tl.date)
                                                            .cloned()
                                                            .unwrap_or_else(new_track_bounds_cell),
                                                        focus_handle: self
                                                            .track_focus
                                                            .get(&tl.date)
                                                            .cloned()
                                                            .unwrap_or_else(|| {
                                                                self.track_focus_fallback.clone()
                                                            }),
                                                        on_hover: on_timeline_hover.clone(),
                                                        on_leave: on_timeline_leave.clone(),
                                                        on_press: on_timeline_press.clone(),
                                                        on_escape: on_timeline_escape.clone(),
                                                    },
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
