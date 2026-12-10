//! Timeline chart rendering — 24-hour horizontal bar with per-app segments.
//!
//! `DayTimelineChart` is the full dashboard view (hour markers below the
//! track). `DayTimelineRow` is the compact per-day row used by Reports'
//! stacked day timelines (date label + track, no per-row hour labels).

use std::sync::Arc;

use gpui::prelude::*;
use gpui::*;
use gpui_component::v_flex;

use crate::theme::{self, sp};

use crate::dashboard::domain::DayTimeline;

fn timeline_is_empty(timeline: &DayTimeline) -> bool {
    timeline.buckets.iter().all(|b| b.fragments.is_empty())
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
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _window: &mut Window,
        _cx: &mut App,
    ) {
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
                let color = Hsla {
                    a: 0.75,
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

/// The segment track (no hour markers). An empty day renders the bare
/// track so stacked rows keep a visible row per day.
fn render_timeline_track(
    cx: &mut App,
    timeline: &Arc<DayTimeline>,
    track_height: Pixels,
) -> AnyElement {
    let border = theme::border(cx);
    div()
        .relative()
        .w_full()
        .h(track_height)
        .bg(border)
        .rounded(px(4.0))
        .overflow_hidden()
        .child(TimelineTrackElement {
            timeline: timeline.clone(),
            muted: theme::text_muted(cx),
        })
        .into_any_element()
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
}

impl RenderOnce for DayTimelineChart {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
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
            .child(render_timeline_track(cx, &self.timeline, track_height))
            .child(div().relative().w_full().h(px(40.0)).children(hour_markers))
            .into_any_element()
    }
}

/// Compact one-day timeline row for stacked timelines: date label + track.
pub struct DayTimelineRow {
    pub timeline: Arc<DayTimeline>,
}

impl RenderOnce for DayTimelineRow {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        gpui_component::h_flex()
            .gap_3()
            .items_center()
            .child(
                div()
                    .w(px(88.0))
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(theme::text_label(cx))
                    .child(self.timeline.date.format("%Y-%m-%d").to_string()),
            )
            .child(div().flex_1().min_w_0().child(render_timeline_track(
                cx,
                &self.timeline,
                px(20.0),
            )))
            .into_any_element()
    }
}
