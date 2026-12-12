//! Shared chart rendering components used by Dashboard and Reports screens.
//! Types defined here so both screens use the same data structures.

use std::sync::Arc;

use chrono::NaiveDate;
use gpui::prelude::*;
use gpui::{AnyElement, App, Hsla, SharedString, Window, div, px};
use gpui_component::ActiveTheme;
use gpui_component::chart::{BarChart, PieChart};
use gpui_component::scroll::ScrollableElement;
use gpui_component::{h_flex, v_flex};

use crate::theme::{self, rad, sp};

/// Trait abstracting over bar-like data so `daily_bar_chart` works with
/// types like `DailyBar` (reports).
pub trait HasBarData {
    fn date(&self) -> NaiveDate;
    fn total_millis(&self) -> f64;
}

/// One slice in a usage breakdown pie chart.
#[derive(Debug, Clone, PartialEq)]
pub struct Slice {
    pub app_class: String,
    pub display_name: String,
    /// Explicit hex color parsed once at build time; `None` when the
    /// slice carries none (render falls back to the theme palette).
    pub color_hsla: Option<Hsla>,
    pub percentage: f64,
    /// Aggregated tail slice beyond the per-pie cap (label "Other");
    /// rendered muted regardless of palette/hex color.
    pub other: bool,
}

/// Column pitch (px per day) at large ranges: at or above this many days
/// the bars no longer fit the card and the plot scrolls horizontally
/// behind a fixed external y-axis.
const PX_PER_DAY: f32 = 54.0;

/// Largest day count that still fits the card without scrolling
/// (16 days × 54px ≈ 864px, below a default-width window's card).
const FIT_DAY_COUNT: usize = 16;

/// Render a bar chart for daily screen time (values clamped to 0-24h).
///
/// Small ranges fill the card width (raised `max_band_width` so few bars
/// are not capped at the kit default 30px). Large ranges scroll
/// horizontally with a fixed external y-axis column (0h..24h step 2h)
/// outside the scroller and the kit value axis disabled, so no axis is
/// drawn twice.
pub struct DailyBarChart<T: HasBarData + Clone + 'static> {
    pub data: Vec<T>,
}

impl<T: HasBarData + Clone + 'static> RenderOnce for DailyBarChart<T> {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        if self.data.is_empty() {
            return EmptyState {
                message: "No usage data for the selected range.".into(),
            }
            .render(window, cx)
            .into_any_element();
        }

        let fill = cx.theme().chart_2;
        let n = self.data.len();
        // Tick count follows the data-driven domain (max 1 tick per hour,
        // 13 max) so rounded hour labels never duplicate at small maxima.
        let max_hours = self
            .data
            .iter()
            .map(|d| (d.total_millis() / 3_600_000.0).clamp(0.0, 24.0))
            .fold(0.0_f64, f64::max);
        let tick_count = (max_hours.ceil() as usize + 1).clamp(2, 13);
        let sub_hour = max_hours < 2.0;
        let chart = |data: Vec<T>, value_axis: bool| {
            BarChart::new(data)
                .band(|d: &T| d.date().format("%m/%d").to_string())
                .value(|d: &T| (d.total_millis() / 3_600_000.0).clamp(0.0, 24.0))
                .fill(move |_: &T, _, _, _| fill)
                .tooltip_value(|_: &T, v: f64| gpui::SharedString::from(format!("{v:.1}h")))
                .value_axis(value_axis)
                .value_tick_count(tick_count)
                .value_tick_format(move |v: f64| {
                    if sub_hour {
                        format!("{v:.1}h")
                    } else {
                        format!("{}h", v.round() as i64)
                    }
                })
                .label_axis(true)
                .max_band_width(px(200.0))
                .padding_inner(0.25)
        };

        if n <= FIT_DAY_COUNT {
            div()
                .h(px(300.0))
                .w_full()
                .child(chart(self.data, true))
                .into_any_element()
        } else {
            // Fixed y-axis: labels evenly spaced over the plot height.
            let mut axis_labels: Vec<AnyElement> = (0..=12)
                .map(|i| {
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_end()
                        .text_xs()
                        .text_color(theme::text_muted(cx))
                        .child(format!("{}h", i * 2))
                        .into_any_element()
                })
                .collect();
            // Kit paints the value axis top-to-bottom as max..min; our
            // external column reads top-to-bottom as 24h..0h.
            axis_labels.reverse();

            h_flex()
                .h(px(300.0))
                .gap_2()
                .child(v_flex().w(px(28.0)).h_full().gap_0().children(axis_labels))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .overflow_x_scrollbar()
                        .child(
                            div()
                                .w(px(n as f32 * PX_PER_DAY))
                                .h_full()
                                .child(chart(self.data, false)),
                        ),
                )
                .into_any_element()
        }
    }
}

/// [`DailyBarChart`] as its own entity: kit chart hover notifies the
/// painting view, so owning the chart here scopes hover repaints to this
/// subtree instead of the whole App window. State is pushed from the
/// per-screen VM sync path (`sync_reports`).
pub struct DailyBarChartView<T: HasBarData + Clone + 'static> {
    pub data: Vec<T>,
}

impl<T: HasBarData + Clone + 'static> Render for DailyBarChartView<T> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        DailyBarChart {
            data: self.data.clone(),
        }
        .render(window, cx)
    }
}

/// Render a donut pie chart with optional legend below it.
///
/// `id` must be unique per panel instance: the kit PieChart defaults to a
/// caller-location element id, so two panels from this one construction
/// site would share one hover/appear state and flash against each other.
pub struct PieChartPanel {
    pub id: &'static str,
    /// Arc-wrapped so per-render construction clones pointers, not the
    /// slice strings (render re-runs on every notify, e.g. pie hover).
    pub slices: Vec<Arc<Slice>>,
    pub show_legend: bool,
    /// App to emphasize (its slice at full opacity, all others dimmed);
    /// `None` renders every slice at its base color. Only ever set (by
    /// the owning screen) to a named slice's app — see
    /// [`resolve_pie_emphasis`].
    pub emphasized_app_class: Option<String>,
}

/// Resolve which app a pie should emphasize: the active app only when a
/// named (non-"Other") slice carries it. An app folded into "Other" —
/// or no active app — emphasizes nothing.
pub fn resolve_pie_emphasis(slices: &[Arc<Slice>], active_app: Option<&str>) -> Option<String> {
    let app = active_app?;
    slices
        .iter()
        .find(|s| !s.other && s.app_class == app)
        .map(|s| s.app_class.clone())
}

/// Slice paint alpha under pie emphasis: emphasized slice full opacity,
/// every other slice dimmed; no emphasis → base alpha.
fn emphasized_alpha(slice: &Slice, emphasized: Option<&str>) -> f32 {
    match emphasized {
        None => 1.0,
        Some(app) if !slice.other && slice.app_class == app => 1.0,
        Some(_) => 0.25,
    }
}

impl PieChartPanel {
    /// Return the best display label for a slice: display_name if non-empty, else app_class.
    fn slice_label(s: &Slice) -> &str {
        if s.display_name.is_empty() {
            &s.app_class
        } else {
            &s.display_name
        }
    }

    /// Resolve one slice color: muted for the aggregated "Other" slice,
    /// else the hex parsed once at build time when the slice carries a
    /// valid one, otherwise the kit chart palette by slice index. No
    /// string parsing happens here.
    fn slice_colors(cx: &App, slices: &[Arc<Slice>], emphasized: Option<&str>) -> Vec<Hsla> {
        slices
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let base = if s.other {
                    theme::text_muted(cx)
                } else {
                    s.color_hsla.unwrap_or_else(|| theme::chart_color(cx, i))
                };
                Hsla {
                    a: base.a * emphasized_alpha(s, emphasized),
                    ..base
                }
            })
            .collect()
    }
}

impl RenderOnce for PieChartPanel {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        if self.slices.is_empty() {
            return div()
                .h(px(338.0))
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme::chart_text(cx))
                        .child("No data.".to_string()),
                )
                .into_any_element();
        }

        let colors = Self::slice_colors(cx, &self.slices, self.emphasized_app_class.as_deref());
        // Datum carries its resolved color so the kit color closure is
        // O(1) per slice instead of a linear ptr_eq search (was O(n²)
        // over unbounded slice counts).
        let chart_slices: Vec<(Arc<Slice>, Hsla)> = self
            .slices
            .iter()
            .cloned()
            .zip(colors.iter().copied())
            .collect();
        let chart = div()
            .h(px(230.0))
            .overflow_hidden()
            .child(
                PieChart::new(chart_slices)
                    .id(self.id)
                    .interactive(true)
                    .appear_key(self.id)
                    .value(|s: &(Arc<Slice>, Hsla)| s.0.percentage as f32)
                    .color(|s: &(Arc<Slice>, Hsla)| s.1)
                    .inner_radius(45.)
                    .outer_radius(80.)
                    .label(|s: &(Arc<Slice>, Hsla)| {
                        SharedString::from(format!(
                            "{} {:.1}%",
                            Self::slice_label(&s.0),
                            s.0.percentage
                        ))
                    }),
            )
            .into_any_element();

        if !self.show_legend {
            return chart;
        }

        let legend_items: Vec<AnyElement> = self
            .slices
            .iter()
            .zip(colors.iter())
            .map(|(s, color)| {
                h_flex()
                    .gap_2()
                    .items_center()
                    .w_full()
                    .child(div().size(px(10.0)).rounded(rad::full()).bg(*color))
                    .child(
                        div()
                            .flex_1()
                            .overflow_x_hidden()
                            .text_xs()
                            .text_color(theme::chart_text(cx))
                            .child(format!("{}  {:.1}%", Self::slice_label(s), s.percentage)),
                    )
                    .into_any_element()
            })
            .collect();

        let legend = div()
            .id(format!("chart-legend-{}", self.id))
            .w_full()
            .max_h(px(110.0))
            .overflow_y_scroll()
            .overflow_x_hidden()
            .child(v_flex().gap_1().children(legend_items))
            .into_any_element();

        v_flex()
            .gap_2()
            .child(chart)
            .child(legend)
            .into_any_element()
    }
}

/// [`PieChartPanel`] as its own entity (see [`DailyBarChartView`] for why).
pub struct PieChartView {
    pub id: &'static str,
    pub slices: Vec<Arc<Slice>>,
    /// See [`PieChartPanel::emphasized_app_class`]; pushed by the owning
    /// screen when its timeline selection changes.
    pub emphasized_app_class: Option<String>,
}

impl Render for PieChartView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        PieChartPanel {
            id: self.id,
            slices: self.slices.clone(),
            show_legend: true,
            emphasized_app_class: self.emphasized_app_class.clone(),
        }
        .render(window, cx)
    }
}

/// Centered empty-state placeholder shown when no chart data is available.
pub struct EmptyState {
    pub message: SharedString,
}

impl RenderOnce for EmptyState {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        div()
            .py(sp::LG)
            .w_full()
            .items_center()
            .justify_center()
            .child(
                div()
                    .text_sm()
                    .text_color(theme::text_muted(cx))
                    .child(self.message),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slice(app_class: &str, other: bool) -> Arc<Slice> {
        Arc::new(Slice {
            app_class: app_class.to_string(),
            display_name: app_class.to_string(),
            color_hsla: None,
            percentage: 10.0,
            other,
        })
    }

    // Given named slices plus an aggregated "Other"
    // When the active app has a named slice
    // Then that app is emphasized; when it was folded into "Other"
    // (or nothing is active) nothing is emphasized.
    #[test]
    fn pie_emphasis_requires_a_named_slice() {
        let slices = vec![
            slice("app.a", false),
            slice("app.b", false),
            slice("Other", true),
        ];
        assert_eq!(
            resolve_pie_emphasis(&slices, Some("app.b")),
            Some("app.b".to_string())
        );
        assert_eq!(resolve_pie_emphasis(&slices, Some("app.folded")), None);
        assert_eq!(resolve_pie_emphasis(&slices, Some("Other")), None);
        assert_eq!(resolve_pie_emphasis(&slices, None), None);
    }

    // Given an emphasized app
    // When slice alphas are derived
    // Then the emphasized slice is full opacity and every other slice
    // (including "Other") is dimmed; with no emphasis all are full.
    #[test]
    fn pie_emphasis_dims_all_other_slices() {
        let emphasized = slice("app.a", false);
        let other_named = slice("app.b", false);
        let other = slice("Other", true);
        assert_eq!(emphasized_alpha(&emphasized, Some("app.a")), 1.0);
        assert_eq!(emphasized_alpha(&other_named, Some("app.a")), 0.25);
        assert_eq!(emphasized_alpha(&other, Some("app.a")), 0.25);
        assert_eq!(emphasized_alpha(&other_named, None), 1.0);
    }
}
