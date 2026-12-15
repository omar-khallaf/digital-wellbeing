//! Timeline chart rendering — 24-hour horizontal bar with per-app segments.
//!
//! `DayTimelineChart` is the full dashboard view (hour markers below the
//! track). `DayTimelineRow` is the compact per-day row used by Reports'
//! stacked day timelines (date label + track, no per-row hour labels).
//!
//! Both tracks are clickable: hover previews an interval (popup card +
//! same-app highlight scoped to that day), click pins it. Handlers are
//! events outside render — they resolve the pointer x against the last
//! painted track bounds (recorded by the track element's prepaint into
//! a shared cell) and report the resolved block key to the owning
//! entity through `TimelineTrackInteraction` callbacks.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::*;
use gpui_component::v_flex;

use crate::chart::EmptyState;
use crate::dashboard::selection::{
    BlockKey, HIT_TOLERANCE_PX, IntervalPopup, IntervalSelection, block_at_x_px,
    block_centre_fraction, fragment_alpha, popup_for,
};
use crate::theme::{self, rad, sp};

use super::screen::DashboardScreen;
use crate::dashboard::domain::DayTimeline;

fn timeline_is_empty(timeline: &DayTimeline) -> bool {
    timeline.buckets.iter().all(|b| b.fragments.is_empty())
}

/// Last painted track bounds, shared between the track element (which
/// records them at prepaint) and the track's pointer handlers (which
/// read them at event time to convert a window x into a track x).
pub type TrackBoundsCell = Rc<Cell<Option<Bounds<Pixels>>>>;

pub fn new_track_bounds_cell() -> TrackBoundsCell {
    Rc::new(Cell::new(None))
}

/// Track pointer callback: hover/press resolved to a block key
/// (`None` over a gap / on a gap press).
pub type BlockKeyHandler = Arc<dyn Fn(Option<BlockKey>, &mut App)>;

/// Track mouse-leave callback, scoped to the left track's day so a
/// stale leave (delivered after the next row's move) cannot clear
/// another row's preview.
pub type BlockLeaveHandler = Arc<dyn Fn(chrono::NaiveDate, &mut App)>;

/// Per-track interaction wiring supplied by the owning screen entity:
/// pointer/key callbacks (events, never invoked during render) plus
/// the bounds cell and focus handle the track handlers need.
pub struct TimelineTrackInteraction {
    pub element_id: SharedString,
    pub bounds: TrackBoundsCell,
    pub focus_handle: FocusHandle,
    pub on_hover: BlockKeyHandler,
    pub on_leave: BlockLeaveHandler,
    pub on_press: BlockKeyHandler,
    /// Escape key while the track holds focus.
    pub on_escape: Arc<dyn Fn(&mut App)>,
}

/// Resolve a window-space pointer x to a block key via the shared
/// bounds cell. Pure hit-testing lives in `selection::block_at_x_px`.
fn key_at_window_x(
    timeline: &DayTimeline,
    bounds: &TrackBoundsCell,
    window_x: Pixels,
) -> Option<BlockKey> {
    let bounds = bounds.get()?;
    let x_px = (window_x - bounds.left()).as_f32();
    block_at_x_px(timeline, x_px, bounds.size.width.as_f32(), HIT_TOLERANCE_PX)
}

/// One timeline track painted as a single element. Segments and hour
/// dividers are quads painted from the precomputed buckets, so a repaint
/// allocates no per-segment divs (style/layout nodes); Reports stacks
/// up to 90 of these rows in one page. Gap/idle regions are not painted:
/// they were border-colored divs over the border-colored track, i.e.
/// invisible no-ops, so skipping them is visually identical.
struct TimelineTrackElement {
    timeline: Arc<DayTimeline>,
    muted: Hsla,
    /// App whose segments paint full-opacity while every other app
    /// dims; `None` paints all at the base alpha.
    highlighted_app: Option<String>,
    bounds: TrackBoundsCell,
}

fn track_quad(bounds: Bounds<Pixels>, color: Hsla) -> PaintQuad {
    PaintQuad {
        bounds,
        corner_radii: Corners::default(),
        background: color.into(),
        border_widths: Edges::default(),
        border_color: color,
        border_style: BorderStyle::default(),
    }
}

impl Element for TimelineTrackElement {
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
        // Record painted bounds for the track's pointer handlers. This
        // is element-local bookkeeping into the shared cell (inserting
        // a hitbox at prepaint is the same gpui pattern), never an
        // entity update — handlers run as events outside render.
        self.bounds.set(Some(bounds));
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _prepaint: &mut (),
        window: &mut Window,
        _cx: &mut App,
    ) {
        let width = bounds.size.width;
        let height = bounds.size.height;
        // Each fragment is positioned at its absolute start offset within
        // the hour — no cumulative stacking, so idle gaps between
        // intervals in the same hour stay visible (the border-colored
        // track shows through where no fragment paints).
        for (hour, bucket) in self.timeline.buckets.iter().enumerate() {
            for frag in &bucket.fragments {
                if frag.is_gap {
                    continue;
                }
                let left = (hour as f32 + frag.start_offset as f32 / 3_600_000.0) / 24.0;
                let w = (frag.millis as f32 / 3_600_000.0) / 24.0;
                // Highlight derives from selection state: same-app
                // fragments full opacity, all other apps dimmed.
                let color = Hsla {
                    a: fragment_alpha(frag, self.highlighted_app.as_deref()),
                    ..frag.color
                };
                window.paint_quad(track_quad(
                    Bounds {
                        origin: point(bounds.left() + width * left, bounds.top()),
                        size: size(width * w, height),
                    },
                    color,
                ));
            }
        }
        let divider = Hsla {
            a: 0.45,
            ..self.muted
        };
        for hour in 1..24 {
            window.paint_quad(track_quad(
                Bounds {
                    origin: point(bounds.left() + width * (hour as f32 / 24.0), bounds.top()),
                    size: size(px(1.0), height),
                },
                divider,
            ));
        }
    }
}

/// Popup card contents, precomputed by the parent render from the
/// active block; this stateless leaf only lays the fields out.
pub struct IntervalPopupCard {
    pub popup: IntervalPopup,
}

impl RenderOnce for IntervalPopupCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        v_flex()
            .w(px(228.0))
            .flex_none()
            .gap_1()
            .px(sp::SM)
            .py(sp::SM)
            .rounded(rad::md())
            .bg(theme::surface(cx))
            .border_1()
            .border_color(theme::border(cx))
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::text_primary(cx))
                    .child(self.popup.display_name),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme::text_secondary(cx))
                    .child(self.popup.range_line),
            )
            .child(div().h(px(1.0)).w_full().bg(theme::border(cx)))
            .child(
                div()
                    .text_xs()
                    .text_color(theme::text_muted(cx))
                    .child(self.popup.aggregate_line),
            )
    }
}

/// Half the popup card's width in px (card is 228px wide).
const POPUP_HALF_WIDTH_PX: f32 = 114.0;

/// Absolutely position the popup above the track, centred on the
/// segment but clamped so the card stays inside the track width.
fn popup_element(
    window: &mut Window,
    cx: &mut App,
    timeline: &DayTimeline,
    key: &BlockKey,
    popup: IntervalPopup,
    track_height: Pixels,
    bounds: &TrackBoundsCell,
) -> Option<AnyElement> {
    let centre = block_centre_fraction(timeline, key)?;
    let half_fraction = bounds
        .get()
        .filter(|b| b.size.width.as_f32() > 0.0)
        .map(|b| POPUP_HALF_WIDTH_PX / b.size.width.as_f32())
        .unwrap_or(0.18)
        .min(0.45);
    let left_fraction = (centre - half_fraction).clamp(0.0, 1.0 - 2.0 * half_fraction);
    Some(
        div()
            .absolute()
            .bottom(px(track_height.as_f32() + 6.0))
            .left(DefiniteLength::Fraction(left_fraction))
            .w(DefiniteLength::Fraction(2.0 * half_fraction))
            .flex()
            .justify_center()
            .child(RenderOnce::render(IntervalPopupCard { popup }, window, cx))
            .into_any_element(),
    )
}

/// The interactive track plus its popup (when `active` keys a block in
/// this timeline). The popup is a sibling of the overflow-hidden track
/// so it can paint above the track instead of being clipped by it.
fn render_timeline_track(
    window: &mut Window,
    cx: &mut App,
    timeline: &Arc<DayTimeline>,
    track_height: Pixels,
    active: Option<&BlockKey>,
    interaction: &TimelineTrackInteraction,
    day_label: &str,
) -> AnyElement {
    let border = theme::border(cx);
    let highlighted_app: Option<String> = active
        .filter(|key| key.date == timeline.date)
        .map(|key| key.app_class.clone());

    let hover_timeline = timeline.clone();
    let hover_bounds = interaction.bounds.clone();
    let on_hover = interaction.on_hover.clone();
    let on_leave = interaction.on_leave.clone();
    let leave_date = timeline.date;
    let press_timeline = timeline.clone();
    let press_bounds = interaction.bounds.clone();
    let on_press = interaction.on_press.clone();
    let on_escape = interaction.on_escape.clone();

    let track = div()
        .id(interaction.element_id.clone())
        .relative()
        .w_full()
        .h(track_height)
        .bg(border)
        .rounded(px(4.0))
        .overflow_hidden()
        .track_focus(&interaction.focus_handle)
        .on_mouse_move(move |event, _window, app| {
            if event.pressed_button.is_some() {
                return;
            }
            let key = key_at_window_x(&hover_timeline, &hover_bounds, event.position.x);
            on_hover(key, app);
        })
        // Mouse-leave of the timeline component ends the hover preview
        // (popup, preview highlight, pie preview emphasis) without
        // needing a gap hover; a pin is unaffected. `on_hover(false)`
        // is gpui's per-element leave signal — `on_mouse_exit` fires
        // only when the pointer exits the window. The popup-owning
        // wrapper's bounds coincide with this track's, so the track
        // handler covers the component. Input-modality-independent:
        // Esc (keyboard) must not itself look like a mouse-leave.
        // The leave is scoped to this track's day: gpui delivers
        // hover updates in dispatch order per element (and defers
        // frame-level checks), so a previous row's leave can arrive
        // after the next row's move set its preview — the scoped
        // clear leaves that newer preview intact.
        .hover_listener_mode(HoverListenerMode::InputModalityIndependent)
        .on_hover(move |entered, _window, app| {
            if !*entered {
                on_leave(leave_date, app);
            }
        })
        .on_mouse_down(MouseButton::Left, move |event, _window, app| {
            let key = key_at_window_x(&press_timeline, &press_bounds, event.position.x);
            on_press(key, app);
        })
        .on_key_down(move |event, _window, app| {
            if event.keystroke.key == "escape" {
                on_escape(app);
            }
        })
        .child(TimelineTrackElement {
            timeline: timeline.clone(),
            muted: theme::text_muted(cx),
            highlighted_app: highlighted_app.clone(),
            bounds: interaction.bounds.clone(),
        });

    let mut wrapper = div().relative().w_full().child(track);
    if let Some(key) = active.filter(|key| key.date == timeline.date)
        && let Some(popup) = popup_for(timeline, key, day_label)
        && let Some(popup_el) = popup_element(
            window,
            cx,
            timeline,
            key,
            popup,
            track_height,
            &interaction.bounds,
        )
    {
        wrapper = wrapper.child(popup_el);
    }
    wrapper.into_any_element()
}

/// Hour labels for markers 01:00–23:00 (consts: no per-render formatting).
const HOUR_LABELS: [&str; 23] = [
    "01:00", "02:00", "03:00", "04:00", "05:00", "06:00", "07:00", "08:00", "09:00", "10:00",
    "11:00", "12:00", "13:00", "14:00", "15:00", "16:00", "17:00", "18:00", "19:00", "20:00",
    "21:00", "22:00", "23:00",
];

/// 24‑hour horizontal timeline bar with per‑app segments and hour markers.
pub struct DayTimelineChart {
    pub timeline: Arc<DayTimeline>,
    /// Active selection key (preview over pin), when its day is this
    /// chart's day; drives highlight + popup.
    pub active: Option<BlockKey>,
    pub interaction: TimelineTrackInteraction,
}

impl RenderOnce for DayTimelineChart {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        if timeline_is_empty(&self.timeline) {
            return div()
                .py(sp::LG)
                .w_full()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme::text_muted(cx))
                        .child("No timeline data for this day."),
                )
                .into_any_element();
        }

        let track_height = px(48.0);
        let muted = theme::text_muted(cx);

        // Each label lives in a 1/24‑wide wrapper centred on the divider so the
        // text is visually aligned below its line rather than starting at it.
        let hour_markers: Vec<AnyElement> = (1..24)
            .map(|hour| {
                div()
                    .absolute()
                    .top(px(0.0))
                    .left(DefiniteLength::Fraction((hour as f32 - 0.5) / 24.0))
                    .w(DefiniteLength::Fraction(1.0 / 24.0))
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .text_size(px(9.0))
                            .text_color(Hsla { a: 0.75, ..muted })
                            .child(HOUR_LABELS[hour - 1]),
                    )
                    .into_any_element()
            })
            .collect();

        v_flex()
            .gap_1()
            .child(render_timeline_track(
                window,
                cx,
                &self.timeline,
                track_height,
                self.active.as_ref(),
                &self.interaction,
                "Today",
            ))
            .child(div().relative().w_full().h(px(40.0)).children(hour_markers))
            .into_any_element()
    }
}

/// Dashboard day-timeline entity: owns the timeline, its hover/pin
/// selection, painted track bounds, and track focus. Interaction
/// handlers (events, never render) mutate only this entity and notify
/// it, so hover/press/Esc repaints never re-render the whole
/// `DashboardScreen`; the gated pie emphasis sync reaches the screen
/// through the weak back-reference (screen is not leased on the
/// interaction path).
pub struct DashboardTimelineView {
    timeline: Option<Arc<DayTimeline>>,
    selection: IntervalSelection,
    track_bounds: TrackBoundsCell,
    track_focus: FocusHandle,
    screen: WeakEntity<DashboardScreen>,
}

impl DashboardTimelineView {
    pub fn new(screen: WeakEntity<DashboardScreen>, cx: &mut Context<'_, Self>) -> Self {
        Self {
            timeline: None,
            selection: IntervalSelection::default(),
            track_bounds: new_track_bounds_cell(),
            track_focus: cx.focus_handle(),
            screen,
        }
    }

    /// Push a republished timeline (from `DashboardScreen::apply_vm`,
    /// outside render): re-match preview/pin against it, notify self
    /// only when the timeline Arc or the selection actually changed,
    /// and return the active app class. The caller performs the pie
    /// emphasis sync: on this path the screen is already leased by
    /// `apply_vm` (a nested `screen.update` would double-lease panic)
    /// and the pie slices are pushed right after, so `apply_vm`
    /// syncs emphasis itself via the gated `sync_pie_emphasis`.
    pub fn set_timeline(
        &mut self,
        timeline: Option<Arc<DayTimeline>>,
        cx: &mut Context<'_, Self>,
    ) -> Option<String> {
        let timeline_changed = match (&self.timeline, &timeline) {
            (Some(current), Some(next)) => !Arc::ptr_eq(current, next),
            (None, None) => false,
            _ => true,
        };
        let scope: Vec<&DayTimeline> = timeline.as_deref().into_iter().collect();
        let selection_changed = self.selection.refresh(&scope);
        self.timeline = timeline;
        if timeline_changed || selection_changed {
            cx.notify();
        }
        self.selection.active().map(|key| key.app_class.clone())
    }

    /// Timeline hover event (outside render): preview the resolved
    /// block, or end the preview when the pointer is over a gap/left.
    pub(crate) fn set_preview(&mut self, key: Option<BlockKey>, cx: &mut Context<'_, Self>) {
        if self.selection.set_preview(key) {
            cx.notify();
            self.sync_pie_emphasis(cx);
        }
    }

    /// Timeline mouse-leave (outside render): end the hover preview
    /// only when it belongs to the day whose track was left (a stale
    /// leave must not clear a newer row's preview); a pin survives.
    pub(crate) fn leave_timeline(&mut self, date: chrono::NaiveDate, cx: &mut Context<'_, Self>) {
        if self.selection.clear_preview_for_date(date) {
            cx.notify();
            self.sync_pie_emphasis(cx);
        }
    }

    /// Timeline press event (outside render): pin the resolved block
    /// (re-click pinned or gap press clears; another block moves it).
    pub(crate) fn press_timeline_block(
        &mut self,
        key: Option<BlockKey>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.selection.click(key) {
            cx.notify();
            self.sync_pie_emphasis(cx);
        }
    }

    /// Escape on the focused track: clear the pin.
    pub(crate) fn clear_timeline_pin(&mut self, cx: &mut Context<'_, Self>) {
        if self.selection.clear_pinned() {
            cx.notify();
            self.sync_pie_emphasis(cx);
        }
    }

    /// Push the selection's active app into the screen's gated pie
    /// emphasis sync (the pie entity notifies only on actual change).
    fn sync_pie_emphasis(&self, cx: &mut Context<'_, Self>) {
        let active_app = self.selection.active().map(|key| key.app_class.clone());
        if let Some(screen) = self.screen.upgrade() {
            screen.update(cx, |screen, cx| {
                screen.sync_pie_emphasis(active_app.as_deref(), cx)
            });
        }
    }
}

impl Render for DashboardTimelineView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let Some(timeline) = self.timeline.clone() else {
            return RenderOnce::render(
                EmptyState {
                    message: "No timeline data for this day.".into(),
                },
                window,
                cx,
            )
            .into_any_element();
        };
        // Timeline events are events, not render: upgrade the weak
        // handle and mutate this entity inside each handler.
        let hover_view = cx.weak_entity();
        let on_hover: BlockKeyHandler = Arc::new(move |key, app| {
            if let Some(view) = hover_view.upgrade() {
                view.update(app, |view, cx| view.set_preview(key, cx));
            }
        });
        let leave_view = cx.weak_entity();
        let on_leave: BlockLeaveHandler = Arc::new(move |date, app| {
            if let Some(view) = leave_view.upgrade() {
                view.update(app, |view, cx| view.leave_timeline(date, cx));
            }
        });
        let press_view = cx.weak_entity();
        let on_press: BlockKeyHandler = Arc::new(move |key, app| {
            if let Some(view) = press_view.upgrade() {
                view.update(app, |view, cx| view.press_timeline_block(key, cx));
            }
        });
        let escape_view = cx.weak_entity();
        let on_escape: Arc<dyn Fn(&mut App)> = Arc::new(move |app| {
            if let Some(view) = escape_view.upgrade() {
                view.update(app, |view, cx| view.clear_timeline_pin(cx));
            }
        });
        RenderOnce::render(
            DayTimelineChart {
                timeline: timeline.clone(),
                active: self.selection.active().cloned(),
                interaction: TimelineTrackInteraction {
                    element_id: format!("timeline-track-dashboard-{}", timeline.date).into(),
                    bounds: self.track_bounds.clone(),
                    focus_handle: self.track_focus.clone(),
                    on_hover,
                    on_leave,
                    on_press,
                    on_escape,
                },
            },
            window,
            cx,
        )
        .into_any_element()
    }
}

/// Compact one-day timeline row for stacked timelines: date label + track.
pub struct DayTimelineRow {
    pub timeline: Arc<DayTimeline>,
    pub active: Option<BlockKey>,
    pub interaction: TimelineTrackInteraction,
}

impl RenderOnce for DayTimelineRow {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let day_label = self.timeline.date.format("%Y-%m-%d").to_string();
        gpui_component::h_flex()
            .gap_3()
            .items_center()
            .child(
                div()
                    .w(px(88.0))
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(theme::text_label(cx))
                    .child(day_label.clone()),
            )
            .child(div().flex_1().min_w_0().child(render_timeline_track(
                window,
                cx,
                &self.timeline,
                px(20.0),
                self.active.as_ref(),
                &self.interaction,
                &day_label,
            )))
            .into_any_element()
    }
}
