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

/// A positioned coloured segment within the 24‑hour timeline bar.
pub struct TimelineBarSegment {
    left: f32,
    width: f32,
    color: Hsla,
    track_height: Pixels,
}

impl RenderOnce for TimelineBarSegment {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        div()
            .absolute()
            .top(px(0.0))
            .h(self.track_height)
            .left(DefiniteLength::Fraction(self.left))
            .w(DefiniteLength::Fraction(self.width))
            .bg(self.color)
            .into_any_element()
    }
}

fn timeline_is_empty(timeline: &DayTimeline) -> bool {
    timeline.buckets.iter().all(|b| b.fragments.is_empty())
}

/// The segment track (no hour markers). An empty day renders the bare
/// track so stacked rows keep a visible row per day.
fn render_timeline_track(
    window: &mut Window,
    cx: &mut App,
    timeline: &DayTimeline,
    track_height: Pixels,
) -> AnyElement {
    let border = theme::border(cx);
    let muted = theme::text_muted(cx);
    // Buckets are precomputed on the timeline at build time; rendering
    // re-runs per notify and must not recompute them.
    let buckets = &timeline.buckets;

    // Each fragment (focus or gap) is positioned at its absolute start offset
    // within the hour — no cumulative stacking, so idle gaps between intervals
    // in the same hour are preserved visually.
    let fragments: Vec<AnyElement> = buckets
        .iter()
        .enumerate()
        .flat_map(|(hour, bucket)| {
            let total = 3_600_000i64;
            let hour_fraction = 1.0 / 24.0;
            let mut els: Vec<AnyElement> = Vec::new();

            if bucket.fragments.is_empty() {
                els.push(
                    RenderOnce::render(
                        TimelineBarSegment {
                            left: hour as f32 / 24.0,
                            width: hour_fraction,
                            color: border,
                            track_height,
                        },
                        window,
                        cx,
                    )
                    .into_any_element(),
                );
                return els;
            }

            // Idle gap before the first fragment if it doesn't start at
            // the hour boundary (e.g. tracking began at 05:36, not 05:00).
            if bucket.fragments[0].start_offset > 0 {
                let idle_ratio = bucket.fragments[0].start_offset as f32 / total as f32;
                els.push(
                    RenderOnce::render(
                        TimelineBarSegment {
                            left: hour as f32 / 24.0,
                            width: idle_ratio * hour_fraction,
                            color: border,
                            track_height,
                        },
                        window,
                        cx,
                    )
                    .into_any_element(),
                );
            }

            for frag in &bucket.fragments {
                let seg_ratio = frag.millis as f32 / total as f32;
                let left = (hour as f32 + frag.start_offset as f32 / total as f32) / 24.0;
                let width = seg_ratio * hour_fraction;

                if frag.is_gap {
                    els.push(
                        RenderOnce::render(
                            TimelineBarSegment {
                                left,
                                width,
                                color: border,
                                track_height,
                            },
                            window,
                            cx,
                        )
                        .into_any_element(),
                    );
                } else {
                    let color = theme::color_from_str(&frag.app_class);
                    // Slightly transparent so the 1 px divider lines show through.
                    let segment_bg = Hsla { a: 0.75, ..color };
                    els.push(
                        RenderOnce::render(
                            TimelineBarSegment {
                                left,
                                width,
                                color: segment_bg,
                                track_height,
                            },
                            window,
                            cx,
                        )
                        .into_any_element(),
                    );
                }
            }

            let last = bucket.fragments.last().unwrap();
            let last_end_offset = last.start_offset + last.millis;
            if last_end_offset < total {
                let left = (hour as f32 + last_end_offset as f32 / total as f32) / 24.0;
                let width = (total - last_end_offset) as f32 / total as f32 * hour_fraction;
                els.push(
                    RenderOnce::render(
                        TimelineBarSegment {
                            left,
                            width,
                            color: border,
                            track_height,
                        },
                        window,
                        cx,
                    )
                    .into_any_element(),
                );
            }

            els
        })
        .collect();

    let divider_opacity = 0.45;
    let dividers: Vec<AnyElement> = (1..24)
        .map(|hour| {
            div()
                .absolute()
                .top(px(0.0))
                .h(track_height)
                .left(DefiniteLength::Fraction(hour as f32 / 24.0))
                .w(px(1.0))
                .bg(Hsla {
                    a: divider_opacity,
                    ..muted
                })
                .into_any_element()
        })
        .collect();

    div()
        .relative()
        .w_full()
        .h(track_height)
        .bg(border)
        .rounded(px(4.0))
        .overflow_hidden()
        .children(fragments)
        .children(dividers)
        .into_any_element()
}

/// 24‑hour horizontal timeline bar with per‑app segments and hour markers.
pub struct DayTimelineChart {
    pub timeline: Arc<DayTimeline>,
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
                            .child(format!("{:02}:00", hour)),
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
            ))
            .child(div().relative().w_full().h(px(40.0)).children(hour_markers))
            .into_any_element()
    }
}

/// Compact one-day timeline row for stacked timelines: date label + track.
pub struct DayTimelineRow {
    pub timeline: Arc<DayTimeline>,
}

impl RenderOnce for DayTimelineRow {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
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
                window,
                cx,
                &self.timeline,
                px(20.0),
            )))
            .into_any_element()
    }
}
