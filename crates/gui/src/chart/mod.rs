//! Shared chart rendering components used by Dashboard and Reports screens.
//! Types defined here so both screens use the same data structures.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use chrono::NaiveDate;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, Element, ElementId, GlobalElementId, Hsla, InspectorElementId,
    InteractiveElement, LayoutId, MouseMoveEvent, Pixels, Point, SharedString, Size, Style, Window,
    div, px,
};
use gpui_component::ActiveTheme;
use gpui_component::chart::{BarChart, PieChart};
use gpui_component::scroll::ScrollableElement;
use gpui_component::{h_flex, v_flex};

use crate::components::format_duration;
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
    pub total_millis: i64,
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

/// Band layout inputs handed to the kit `BarChart` below — the only
/// place these are named. Hover zones are NOT derived from them (or
/// from any mirrored copy of the kit's band math): the kit hit-test
/// (`ScaleBand::nearest_index`, gpui-kit `crates/base/src/plot/scale/
/// band.rs:142-159`) rounds the cursor to the nearest band *start*,
/// and re-deriving band starts app-side from assumed plot width /
/// value-axis gutter diverged from the paint live (measured gutter
/// is text-derived in kit prepaint, `bar_chart.rs:785-787` +
/// `chart/mod.rs:236-244`, not a constant). Instead the fill closure
/// records each bar's exact painted frame (see [`BarCentresCell`])
/// and hover resolves by nearest painted centre — the same inputs
/// the kit painted with, at whatever size it actually rendered.
const BAR_PADDING_INNER: f32 = 0.25;
const BAR_PADDING_OUTER: f32 = 0.2;
const BAR_MAX_BAND_WIDTH: f32 = 200.0;

/// One bar's painted horizontal extent, chart-relative:
/// `(left edge, centre)`.
type PaintedBar = (f32, f32);

/// Resolve a chart-relative x (px from the chart bounds' left edge)
/// to a bar index by nearest painted centre, over the frames the
/// kit actually painted (`painted[i]` aligns with datum `i`;
/// `None` = datum absent from the last paint). `None` left of the
/// first painted bar (value-axis gutter / outer padding) or when
/// nothing was painted.
fn bar_index_at_x(x: f32, painted: &[Option<PaintedBar>]) -> Option<usize> {
    let first = painted.iter().flatten().next()?;
    if x < first.0 {
        return None;
    }
    let mut best: Option<(usize, f32)> = None;
    for (index, bar) in painted.iter().enumerate() {
        let Some((_, centre)) = bar else { continue };
        let distance = (x - centre).abs();
        if best.is_none_or(|(_, d)| distance < d) {
            best = Some((index, distance));
        }
    }
    best.map(|(index, _)| index)
}

/// Last painted plot bounds, recorded by [`BarPlotBoundsElement`]
/// prepaint and read by the hover handlers to convert a window-space
/// pointer position into plot-relative coordinates.
pub(crate) type BarPlotBoundsCell = Rc<Cell<Option<Bounds<Pixels>>>>;
/// Painted bar frames `(datum date, left edge, centre)` in
/// chart-relative px, recorded by the kit fill closure during paint
/// (kit `bar_chart.rs:1042-1044` passes each bar's frame; frame
/// origin/size from `plot/shape/bar.rs:189-197` + band offset
/// `bar_chart.rs:1014-1019`) and read by the hover handlers at
/// event time. Cleared on each render so a paint always rewrites
/// the full set for the data it paints.
pub(crate) type BarCentresCell = Rc<RefCell<Vec<(NaiveDate, f32, f32)>>>;
/// Plot pointer-move callback (window-space position).
pub(crate) type BarHoverHandler = Arc<dyn Fn(Point<Pixels>, &mut App)>;
/// Plot mouse-leave callback.
pub(crate) type BarLeaveHandler = Arc<dyn Fn(&mut App)>;

/// Invisible full-size element recording its painted bounds into the
/// shared cell (same pattern as the timeline track element).
struct BarPlotBoundsElement {
    bounds: BarPlotBoundsCell,
}

impl Element for BarPlotBoundsElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let style = Style {
            size: Size::full(),
            ..Style::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _window: &mut Window,
        _cx: &mut App,
    ) {
        self.bounds.set(Some(bounds));
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _prepaint: &mut (),
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }
}

/// App-side bar hover tooltip: precomputed contents and plot-relative
/// placement (already flipped/clamped by the owning entity).
pub(crate) struct BarHoverTooltip {
    pub(crate) title: String,
    pub(crate) value: String,
    pub(crate) x: f32,
    pub(crate) y: f32,
}

/// Render a bar chart for daily screen time (values clamped to 0-24h).
///
/// Small ranges fill the card width (raised `max_band_width` so few bars
/// are not capped at the kit default 30px). Large ranges scroll
/// horizontally with a fixed external y-axis column (0h..24h step 2h)
/// outside the scroller and the kit value axis disabled, so no axis is
/// drawn twice.
pub struct DailyBarChart<T: HasBarData + Clone + 'static> {
    pub data: Vec<T>,
    /// Plot height in px (tier-derived by the owning entity; 300px at
    /// Regular/Wide, 220px in Compact — see `LayoutTier::daily_bar_height_px`).
    pub height_px: f32,
    /// Hovered bar's date (app-side hover, see [`bar_index_at_x`]):
    /// its bar paints at full opacity, every other bar dims.
    pub(crate) hovered_date: Option<NaiveDate>,
    /// Precomputed hover tooltip (contents + placement), when hovered.
    pub(crate) tooltip: Option<BarHoverTooltip>,
    /// Shared bounds/gutter cells and hover handlers wired by the
    /// owning entity (events, never invoked during render).
    pub(crate) bounds: BarPlotBoundsCell,
    pub(crate) centres: BarCentresCell,
    pub(crate) on_hover_move: BarHoverHandler,
    pub(crate) on_hover_leave: BarLeaveHandler,
}

/// Stateless tooltip card for one hovered bar (parent entity precomputes
/// contents and placement; this leaf only lays them out).
fn bar_tooltip_element(tooltip: BarHoverTooltip, cx: &mut App) -> AnyElement {
    div()
        .absolute()
        .left(px(tooltip.x))
        .top(px(tooltip.y))
        .child(
            v_flex()
                .gap_1()
                .px(crate::theme::sp::SM)
                .py(crate::theme::sp::SM)
                .rounded(crate::theme::rad::md())
                .bg(theme::surface(cx))
                .border_1()
                .border_color(theme::border(cx))
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme::text_primary(cx))
                        .child(tooltip.title),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme::text_secondary(cx))
                        .child(tooltip.value),
                ),
        )
        .into_any_element()
}

impl<T: HasBarData + Clone + 'static> RenderOnce for DailyBarChart<T> {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        // Painted centres are rewritten by the fill closure below
        // during this frame's paint; clear first (also on the empty
        // path) so a bar the kit skips — or a frame from before a
        // data replace — cannot linger into hover resolution.
        self.centres.borrow_mut().clear();
        if self.data.is_empty() {
            return EmptyState {
                message: "No usage data for the selected range.".into(),
            }
            .render(window, cx)
            .into_any_element();
        }

        let fill = cx.theme().chart_2;
        let hovered_date = self.hovered_date;
        let n = self.data.len();
        let centres = self.centres.clone();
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
                // Hover is app-side (see `bar_index_at_x`): the kit's
                // own tooltip hit-test rounds to band starts and
                // misresolves bars' right portions to the next bar.
                .interactive(false)
                .fill(move |d: &T, frame, _, _| {
                    // Record the exact painted frame (chart-relative)
                    // for app-side hover resolution — no band math
                    // is re-derived anywhere.
                    centres.borrow_mut().push((
                        d.date(),
                        frame.origin.x,
                        frame.origin.x + frame.size.width / 2.0,
                    ));
                    if hovered_date.is_some_and(|h| d.date() != h) {
                        Hsla { a: 0.45, ..fill }
                    } else {
                        fill
                    }
                })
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
                .max_band_width(px(BAR_MAX_BAND_WIDTH))
                .padding_inner(BAR_PADDING_INNER)
                .padding_outer(BAR_PADDING_OUTER)
        };

        let on_hover_move = self.on_hover_move.clone();
        let on_hover_leave = self.on_hover_leave.clone();
        let plot_bounds = |bounds: BarPlotBoundsCell| {
            div()
                .absolute()
                .inset_0()
                .child(BarPlotBoundsElement { bounds })
                .into_any_element()
        };

        if n <= FIT_DAY_COUNT {
            let mut plot = div()
                .id("daily-bar-plot")
                .relative()
                .h(px(self.height_px))
                .w_full()
                .on_mouse_move(move |event: &MouseMoveEvent, _window, app| {
                    on_hover_move(event.position, app);
                })
                .on_hover(move |entered, _window, app| {
                    if !*entered {
                        on_hover_leave(app);
                    }
                })
                .child(plot_bounds(self.bounds.clone()))
                .child(chart(self.data, true));
            if let Some(tooltip) = self.tooltip {
                plot = plot.child(bar_tooltip_element(tooltip, cx));
            }
            plot.into_any_element()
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

            // Same app-side hover as the fit branch: the scrolled
            // content's painted bounds already include the scroll
            // offset, and painted centres are chart-relative, so the
            // resolver sees scrolled-content coordinates.
            let mut scrolled = div()
                .id("daily-bar-plot-scrolled")
                .w(px(n as f32 * PX_PER_DAY))
                .h_full()
                .relative()
                .on_mouse_move(move |event: &MouseMoveEvent, _window, app| {
                    on_hover_move(event.position, app);
                })
                .on_hover(move |entered, _window, app| {
                    if !*entered {
                        on_hover_leave(app);
                    }
                })
                .child(plot_bounds(self.bounds.clone()))
                .child(chart(self.data, false));
            if let Some(tooltip) = self.tooltip {
                scrolled = scrolled.child(bar_tooltip_element(tooltip, cx));
            }

            h_flex()
                .h(px(self.height_px))
                .gap_2()
                .child(v_flex().w(px(28.0)).h_full().gap_0().children(axis_labels))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .overflow_x_scrollbar()
                        .child(scrolled),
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
    /// Shared sidebar-pin flag; chart height is derived fresh from it
    /// and the viewport width on every render (never stored synced).
    sidebar_pin: Arc<std::sync::atomic::AtomicU8>,
    pub data: Vec<T>,
    /// Hovered bar index (app-side nearest-centre resolution, see
    /// [`bar_index_at_x`]); cleared on plot leave, and filtered
    /// locally in render when a data replace shrinks the range.
    hovered: Option<usize>,
    /// Last painted plot bounds, recorded prepaint by the chart.
    bounds: BarPlotBoundsCell,
    /// Painted bar frames recorded by the kit fill closure at paint.
    centres: BarCentresCell,
}

impl<T: HasBarData + Clone + 'static> DailyBarChartView<T> {
    pub fn new(sidebar_pin: Arc<std::sync::atomic::AtomicU8>) -> Self {
        Self {
            sidebar_pin,
            data: Vec::new(),
            hovered: None,
            bounds: Rc::new(Cell::new(None)),
            centres: Rc::new(RefCell::new(Vec::new())),
        }
    }

    /// Painted frames aligned to `self.data` by datum date
    /// (`None` for a datum absent from the last paint, e.g. data
    /// replaced before the next paint recorded it).
    fn painted_bars(&self) -> Vec<Option<PaintedBar>> {
        let recorded = self.centres.borrow();
        let mut by_date: HashMap<NaiveDate, PaintedBar> = HashMap::with_capacity(recorded.len());
        for (date, left, centre) in recorded.iter() {
            by_date.entry(*date).or_insert((*left, *centre));
        }
        self.data
            .iter()
            .map(|datum| by_date.get(&datum.date()).copied())
            .collect()
    }

    /// Plot pointer move (event time, outside render): resolve the
    /// bar under the pointer by nearest painted centre and repaint
    /// only on an index change.
    fn bar_hover_move(&mut self, position: Point<Pixels>, cx: &mut Context<'_, Self>) {
        let Some(bounds) = self.bounds.get() else {
            return;
        };
        let index = bar_index_at_x(
            position.x.as_f32() - bounds.origin.x.as_f32(),
            &self.painted_bars(),
        );
        if index != self.hovered {
            self.hovered = index;
            cx.notify();
        }
    }

    /// Plot mouse-leave (event time, outside render).
    fn bar_hover_leave(&mut self, cx: &mut Context<'_, Self>) {
        if self.hovered.take().is_some() {
            cx.notify();
        }
    }

    /// Tooltip contents + plot-relative placement for the hovered
    /// bar: the kit tooltip's title/value pair, centred on the bar
    /// and clamped inside the plot width.
    fn bar_tooltip(&self, index: usize, plot_width: f32) -> Option<BarHoverTooltip> {
        let datum = self.data.get(index)?;
        let centre = self.painted_bars().get(index).copied().flatten()?.1;
        // Card is content-sized (~90px at this text); keep its left
        // edge inside the plot so it never clips at the right border.
        let x = (centre - 45.0).clamp(0.0, (plot_width - 90.0).max(0.0));
        Some(BarHoverTooltip {
            title: datum.date().format("%m/%d").to_string(),
            value: format!(
                "{:.1}h",
                (datum.total_millis() / 3_600_000.0).clamp(0.0, 24.0)
            ),
            x,
            y: 6.0,
        })
    }
}

impl<T: HasBarData + Clone + 'static> Default for DailyBarChartView<T> {
    fn default() -> Self {
        Self::new(Arc::new(std::sync::atomic::AtomicU8::new(
            crate::appshell::SidebarPin::Auto.code(),
        )))
    }
}

impl<T: HasBarData + Clone + 'static> Render for DailyBarChartView<T> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let weak = cx.weak_entity();
        let on_hover_move: BarHoverHandler = Arc::new(move |position, app| {
            if let Some(view) = weak.upgrade() {
                view.update(app, |view, cx| view.bar_hover_move(position, cx));
            }
        });
        let weak = cx.weak_entity();
        let on_hover_leave: BarLeaveHandler = Arc::new(move |app| {
            if let Some(view) = weak.upgrade() {
                view.update(app, |view, cx| view.bar_hover_leave(cx));
            }
        });
        // A data replace may have shrunk the range under the pointer.
        let hovered = self.hovered.filter(|i| *i < self.data.len());
        let (hovered_date, tooltip) = match hovered {
            Some(index) => (
                self.data.get(index).map(|d| d.date()),
                self.bounds
                    .get()
                    .and_then(|b| self.bar_tooltip(index, b.size.width.as_f32())),
            ),
            None => (None, None),
        };
        let tier = crate::appshell::LayoutTier::resolve(
            window.viewport_size().width.as_f32(),
            crate::appshell::SidebarPin::load(&self.sidebar_pin),
        )
        .1;
        DailyBarChart {
            height_px: tier.daily_bar_height_px(),
            data: self.data.clone(),
            hovered_date,
            tooltip,
            bounds: self.bounds.clone(),
            centres: self.centres.clone(),
            on_hover_move,
            on_hover_leave,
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
                    .tooltip_name(|s: &(Arc<Slice>, Hsla)| {
                        SharedString::from(Self::slice_label(&s.0))
                    })
                    .tooltip_value(|s: &(Arc<Slice>, Hsla), _value: f32, share: f32| {
                        SharedString::from(format!(
                            "{} ({:.1}%)",
                            format_duration(s.0.total_millis),
                            share
                        ))
                    })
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
            total_millis: 0,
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

    /// Painted `(left, centre)` per bar computed with the kit's own
    /// band formulas — the test oracle for what the kit paints:
    /// `band_scale` extent = width − value-axis gap, offset = gap
    /// (gpui-kit `bar_chart.rs:496-513,521-527`); `ScaleBand`
    /// avg/display-avg/ratio/tick/band-width (`crates/base/src/plot/
    /// scale/band.rs:53-57,103-121,128-140`). Production code never
    /// computes this; it records the frames the kit paints.
    fn kit_painted_bars(width: f32, gap: f32, n: usize) -> Vec<Option<PaintedBar>> {
        let extent = width - gap;
        let avg = extent / n as f32;
        let band_width = (avg * (1.0 - BAR_PADDING_INNER)).min(BAR_MAX_BAND_WIDTH);
        (0..n)
            .map(|i| {
                let left = if n == 1 {
                    gap + (extent - band_width) / 2.0
                } else {
                    let display_avg = (extent - 2.0 * avg * BAR_PADDING_OUTER) / n as f32;
                    let ratio = 1.0 + BAR_PADDING_INNER / (n - 1) as f32;
                    gap + i as f32 * display_avg * ratio + avg * BAR_PADDING_OUTER
                };
                Some((left, left + band_width / 2.0))
            })
            .collect()
    }

    // Given painted frames from the kit band formula at several
    // widths / bar counts (incl. the max-band-width cap binding at
    // 2 bars and a lone centred bar)
    // When the cursor sits at each bar's centre, 1px inside a bar's
    // right edge (the case the kit's nearest-start hit-test got
    // wrong), and either side of each centre midpoint
    // Then nearest-painted-centre resolution returns that bar, and
    // left of the first bar's left edge is inert.
    #[test]
    fn bar_index_resolves_painted_centres_at_multiple_widths() {
        for (width, n) in [
            (500.0_f32, 7_usize),
            (932.0, 9),
            (1400.0, 16),
            (932.0, 2),
            (640.0, 1),
        ] {
            let painted = kit_painted_bars(width, 32.0, n);
            for i in 0..n {
                let (left, centre) = painted[i].unwrap();
                assert_eq!(
                    bar_index_at_x(centre, &painted),
                    Some(i),
                    "width {width} n {n} centre of bar {i}"
                );
                // 1px inside bar i's right edge is still bar i.
                let right_edge = centre + (painted[i].unwrap().1 - left);
                assert_eq!(
                    bar_index_at_x(right_edge - 1.0, &painted),
                    Some(i),
                    "width {width} n {n} right edge of bar {i}"
                );
                if i + 1 < n {
                    let next_centre = painted[i + 1].unwrap().1;
                    let boundary = (centre + next_centre) / 2.0;
                    assert_eq!(
                        bar_index_at_x(boundary - 1.0, &painted),
                        Some(i),
                        "width {width} n {n} boundary-1 after bar {i}"
                    );
                    assert_eq!(
                        bar_index_at_x(boundary + 1.0, &painted),
                        Some(i + 1),
                        "width {width} n {n} boundary+1 after bar {i}"
                    );
                }
            }
            // Left of the first painted bar (gutter / outer pad): inert.
            assert_eq!(bar_index_at_x(painted[0].unwrap().0 - 1.0, &painted), None);
            assert_eq!(bar_index_at_x(0.0, &painted), None);
            // Past the last bar clamps to it (plot area to its right).
            assert_eq!(bar_index_at_x(width - 1.0, &painted), Some(n - 1));
        }
    }

    // Given the live-measured geometry class: 7 bars painted at a
    // 96px step (the spacing measured from the painted chart whose
    // hover boundary the old mirrored resolver missed by ≥40px)
    // When the cursor probes either side of the idx2|idx3 centre
    // midpoint (the painted boundary)
    // Then resolution flips exactly there, at two different
    // value-axis gutters — the resolver follows the painted frames,
    // not any assumed gutter.
    #[test]
    fn bar_index_flips_at_painted_boundary_96px_step() {
        let avg = 96.0 / ((1.0 - 2.0 * BAR_PADDING_OUTER / 7.0) * (1.0 + BAR_PADDING_INNER / 6.0));
        for gap in [32.0_f32, 47.0] {
            let width = gap + 7.0 * avg;
            let painted = kit_painted_bars(width, gap, 7);
            let step = painted[3].unwrap().1 - painted[2].unwrap().1;
            assert!((step - 96.0).abs() < 0.01, "step {step} at gap {gap}");
            let boundary = (painted[2].unwrap().1 + painted[3].unwrap().1) / 2.0;
            assert_eq!(bar_index_at_x(boundary - 1.0, &painted), Some(2));
            assert_eq!(bar_index_at_x(boundary + 1.0, &painted), Some(3));
            // Inside painted bar 3, left of the boundary+... its centre.
            assert_eq!(bar_index_at_x(painted[3].unwrap().1, &painted), Some(3));
        }
    }

    // Given painted frames with gaps (datum absent from last paint)
    // When resolving
    // Then indices stay aligned to datum position, and no paint at
    // all resolves nothing.
    #[test]
    fn bar_index_skips_unpainted_datums() {
        let painted: Vec<Option<PaintedBar>> = vec![Some((20.0, 45.0)), None, Some((100.0, 125.0))];
        assert_eq!(bar_index_at_x(40.0, &painted), Some(0));
        assert_eq!(bar_index_at_x(120.0, &painted), Some(2));
        assert_eq!(bar_index_at_x(10.0, &painted), None);
        assert_eq!(bar_index_at_x(10.0, &[]), None);
        assert_eq!(bar_index_at_x(10.0, &[None, None]), None);
    }

    #[derive(Clone)]
    struct StubBar {
        day: NaiveDate,
    }

    impl HasBarData for StubBar {
        fn date(&self) -> NaiveDate {
            self.day
        }
        fn total_millis(&self) -> f64 {
            3_600_000.0
        }
    }

    // Given painted frames recorded for a previous data set (some
    // dates gone after a replace, one new date unpainted)
    // When the view aligns frames to its current data by date
    // Then positions follow the datum, missing frames are `None`,
    // and hover resolution skips the unpainted datum.
    #[test]
    fn painted_bars_align_by_date_after_data_replace() {
        let d = |day: u32| NaiveDate::from_ymd_opt(2026, 12, day).unwrap();
        let view = DailyBarChartView::<StubBar> {
            data: vec![
                StubBar { day: d(9) },
                StubBar { day: d(10) },
                StubBar { day: d(11) },
            ],
            ..Default::default()
        };
        // Frames recorded for the old range, in paint order.
        view.centres.borrow_mut().extend([
            (d(8), 0.0, 20.0),
            (d(10), 200.0, 225.0),
            (d(9), 100.0, 125.0),
        ]);
        let painted = view.painted_bars();
        assert_eq!(
            painted,
            vec![Some((100.0, 125.0)), Some((200.0, 225.0)), None]
        );
        // Hover at the recorded 12/10 centre resolves datum 1.
        assert_eq!(bar_index_at_x(225.0, &painted), Some(1));
    }
}
