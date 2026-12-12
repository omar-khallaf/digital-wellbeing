//! Clickable-interval selection: pure hover/pin state machine plus the
//! block resolution, hit-testing, and per-day aggregate derivations the
//! timeline tracks render from. No gpui types — screen entities own one
//! [`IntervalSelection`] each and feed it events from outside render.

use chrono::{DateTime, Utc};

use crate::components::format_duration;

use super::domain::{DayTimeline, TimelineBlock, TimelineFragment};
use super::timeline::day_bounds_ms;

/// Pointer snap distance (px): a hover/click this far outside a segment
/// still resolves to it; farther away over a gap is inert.
pub const HIT_TOLERANCE_PX: f32 = 6.0;

/// Paint alpha for a non-gap fragment with no active selection.
const ALPHA_BASE: f32 = 0.75;
/// Paint alpha for same-app fragments under an active selection.
const ALPHA_HIGHLIGHTED: f32 = 1.0;
/// Paint alpha for other-app fragments under an active selection.
const ALPHA_DIMMED: f32 = 0.25;

/// Stable identity of one focus block: its day, app, and start instant.
/// Survives VM wholesale replacement (live re-match on publish).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BlockKey {
    pub date: chrono::NaiveDate,
    pub app_class: String,
    pub start_ms: i64,
}

impl BlockKey {
    pub fn of_block(date: chrono::NaiveDate, block: &TimelineBlock) -> Self {
        Self {
            date,
            app_class: block.app_class.clone(),
            start_ms: block.start.timestamp_millis(),
        }
    }

    fn matches(&self, timeline: &DayTimeline, block: &TimelineBlock) -> bool {
        !block.is_gap
            && self.date == timeline.date
            && self.app_class == block.app_class
            && self.start_ms == block.start.timestamp_millis()
    }
}

/// Effective `[start_ms, end_ms)` span of a block inside its day: the
/// open end resolves to the stored build-time `now`, and both ends clip
/// to the day so midnight-spanning blocks count only their in-day share
/// (mirrors the hourly-bucket clipping).
pub fn effective_span_ms(timeline: &DayTimeline, block: &TimelineBlock) -> (i64, i64) {
    let (day_start, day_end) = day_bounds_ms(timeline.date);
    let start = block.start.timestamp_millis().max(day_start);
    let end = block
        .end
        .map(|e| e.timestamp_millis())
        .unwrap_or_else(|| timeline.now.timestamp_millis())
        .min(day_end)
        .max(start);
    (start, end)
}

/// Resolve an hour fragment to its owning whole block. Fragments of one
/// hour-crossing block share its `block_start_ms`, so identity is stable
/// across hour buckets. Gap fragments own no focus block.
pub fn block_for_fragment<'a>(
    timeline: &'a DayTimeline,
    fragment: &TimelineFragment,
) -> Option<&'a TimelineBlock> {
    if fragment.is_gap {
        return None;
    }
    timeline.blocks.iter().find(|b| {
        !b.is_gap
            && b.app_class == fragment.app_class
            && b.start.timestamp_millis() == fragment.block_start_ms
    })
}

/// Resolve a pointer x position (px from the track's left edge) to the
/// segment under it. Segments within [`HIT_TOLERANCE_PX`] snap; a
/// segment containing the pointer always beats a merely snapped
/// neighbour, and within each class the nearest segment centre wins
/// (earliest start breaks ties). Gaps are inert: beyond tolerance over
/// a gap → `None`.
pub fn block_at_x_px(
    timeline: &DayTimeline,
    x_px: f32,
    track_width_px: f32,
    tolerance_px: f32,
) -> Option<BlockKey> {
    if track_width_px <= 0.0 {
        return None;
    }
    let (day_start, _) = day_bounds_ms(timeline.date);
    let to_px = |ms: i64| (ms - day_start) as f32 / 86_400_000.0 * track_width_px;
    let mut best: Option<(bool, f32, i64, BlockKey)> = None;
    for block in timeline.blocks.iter().filter(|b| !b.is_gap) {
        let (start, end) = effective_span_ms(timeline, block);
        let (left, right) = (to_px(start), to_px(end));
        let distance = if x_px < left {
            left - x_px
        } else if x_px > right {
            x_px - right
        } else {
            0.0
        };
        if distance > tolerance_px {
            continue;
        }
        let centre_distance = (x_px - (left + right) / 2.0).abs();
        let key = BlockKey::of_block(timeline.date, block);
        // Containing candidates (`snapped_only == false`) always rank
        // above snap-only neighbours; centre distance decides within a
        // class, earliest start breaks ties.
        let snapped_only = distance > 0.0;
        let better = match &best {
            None => true,
            Some((best_snapped, best_dist, best_start, _)) => {
                (!snapped_only && *best_snapped)
                    || (snapped_only == *best_snapped
                        && (centre_distance < *best_dist
                            || (centre_distance == *best_dist && key.start_ms < *best_start)))
            }
        };
        if better {
            best = Some((snapped_only, centre_distance, key.start_ms, key));
        }
    }
    best.map(|(_, _, _, key)| key)
}

/// Centre of a block's effective span as a fraction of the day
/// (`0.0`–`1.0`), for anchoring its popup above the segment.
pub fn block_centre_fraction(timeline: &DayTimeline, key: &BlockKey) -> Option<f32> {
    let block = timeline.blocks.iter().find(|b| key.matches(timeline, b))?;
    let (start, end) = effective_span_ms(timeline, block);
    let (day_start, _) = day_bounds_ms(timeline.date);
    Some(((start + end) / 2 - day_start) as f32 / 86_400_000.0)
}

/// Per-day same-app aggregate over the highlighted (non-gap, matching
/// `app_class`) blocks of one `DayTimeline`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppDayAggregate {
    pub total_millis: i64,
    /// Number of highlighted blocks (seeded and open blocks each count
    /// once; an hour-crossing block counts once).
    pub focused_times: usize,
}

pub fn aggregate_for_app(timeline: &DayTimeline, app_class: &str) -> AppDayAggregate {
    let mut aggregate = AppDayAggregate {
        total_millis: 0,
        focused_times: 0,
    };
    for block in timeline
        .blocks
        .iter()
        .filter(|b| !b.is_gap && b.app_class == app_class)
    {
        let (start, end) = effective_span_ms(timeline, block);
        aggregate.total_millis += end - start;
        aggregate.focused_times += 1;
    }
    aggregate
}

/// Fragment paint alpha under the active highlight: same-app segments
/// full opacity, every other app dimmed; no selection → base alpha.
pub fn fragment_alpha(fragment: &TimelineFragment, highlighted_app: Option<&str>) -> f32 {
    match highlighted_app {
        None => ALPHA_BASE,
        Some(app) if !fragment.is_gap && fragment.app_class == app => ALPHA_HIGHLIGHTED,
        Some(_) => ALPHA_DIMMED,
    }
}

/// Precomputed popup-card contents for one block (pure formatting from
/// the stored build-time `now`; rendering only displays these strings).
#[derive(Debug, Clone, PartialEq)]
pub struct IntervalPopup {
    pub display_name: String,
    /// `HH:MM–HH:MM · <duration>` over the block's effective span, plus
    /// ` · ongoing` for an open block.
    pub range_line: String,
    /// `<day_label>: <total> · focused <N> times` aggregate line.
    pub aggregate_line: String,
    pub app_class: String,
}

pub fn popup_for(timeline: &DayTimeline, key: &BlockKey, day_label: &str) -> Option<IntervalPopup> {
    let block = timeline.blocks.iter().find(|b| key.matches(timeline, b))?;
    let (start_ms, end_ms) = effective_span_ms(timeline, block);
    let format_time = |ms: i64| {
        DateTime::<Utc>::from_timestamp_millis(ms)
            .map(|dt| dt.format("%H:%M").to_string())
            .unwrap_or_default()
    };
    let mut range_line = format!(
        "{}–{} · {}",
        format_time(start_ms),
        format_time(end_ms),
        format_duration(end_ms - start_ms)
    );
    if block.end.is_none() {
        range_line.push_str(" · ongoing");
    }
    let aggregate = aggregate_for_app(timeline, &block.app_class);
    Some(IntervalPopup {
        display_name: if block.display_name.is_empty() {
            block.app_class.clone()
        } else {
            block.display_name.clone()
        },
        range_line,
        aggregate_line: format!(
            "{}: {} · focused {} times",
            day_label,
            format_duration(aggregate.total_millis),
            aggregate.focused_times
        ),
        app_class: block.app_class.clone(),
    })
}

/// Hover-preview / click-pin selection state for one screen.
///
/// Preview follows the pointer and reverts to the pin on leave; a click
/// pins (re-click pinned or gap-click clears; click elsewhere moves the
/// pin). `refresh` re-matches both slots against republished timelines.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IntervalSelection {
    pinned: Option<BlockKey>,
    preview: Option<BlockKey>,
}

impl IntervalSelection {
    pub fn pinned(&self) -> Option<&BlockKey> {
        self.pinned.as_ref()
    }

    pub fn preview(&self) -> Option<&BlockKey> {
        self.preview.as_ref()
    }

    /// The key currently driving highlight/popup: preview over pin.
    pub fn active(&self) -> Option<&BlockKey> {
        self.preview.as_ref().or(self.pinned.as_ref())
    }

    /// Pointer moved: `Some` previews that block, `None` (gap/leave)
    /// ends the preview. Returns whether state changed.
    pub fn set_preview(&mut self, key: Option<BlockKey>) -> bool {
        if self.preview == key {
            return false;
        }
        self.preview = key;
        true
    }

    /// Click on a block pins it (clicking the pinned block clears the
    /// pin); click on a gap/empty (`None`) clears the pin. Returns
    /// whether state changed.
    pub fn click(&mut self, key: Option<BlockKey>) -> bool {
        let next = match key {
            Some(clicked) if self.pinned.as_ref() == Some(&clicked) => None,
            other => other,
        };
        if self.pinned == next {
            return false;
        }
        self.pinned = next;
        true
    }

    /// Esc: clear the pin only (an active hover may keep previewing).
    pub fn clear_pinned(&mut self) -> bool {
        self.pinned.take().is_some()
    }

    /// Re-match preview and pin against republished timelines in scope:
    /// a slot whose block vanished (or whose day left scope) clears.
    /// Returns whether state changed.
    pub fn refresh(&mut self, timelines: &[&DayTimeline]) -> bool {
        let mut changed = false;
        for slot in [&mut self.preview, &mut self.pinned] {
            let survives = slot.as_ref().is_some_and(|key| {
                timelines
                    .iter()
                    .any(|tl| tl.blocks.iter().any(|b| key.matches(tl, b)))
            });
            if !survives && slot.take().is_some() {
                changed = true;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard::timeline::build_day_timeline;
    use chrono::NaiveDate;
    use std::collections::HashMap;
    use wellbeing_core::{AppClass, DayEventRow, EventType};

    const DAY: i64 = 1_748_736_000_000; // 2025-06-01 00:00 UTC

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2025, 6, 1).unwrap()
    }

    fn at(minutes: i64) -> i64 {
        DAY + minutes * 60_000
    }

    fn row(event_type: EventType, timestamp: i64, app_class: &str) -> DayEventRow {
        DayEventRow {
            id: 0,
            event_type,
            timestamp,
            app_class: AppClass::new(app_class).unwrap(),
            title: wellbeing_core::WindowTitle::new(""),
            user_id: 0,
        }
    }

    fn build(events: Vec<DayEventRow>, now_ms: i64, seed: Option<(i64, AppClass)>) -> DayTimeline {
        let now = DateTime::from_timestamp_millis(now_ms).unwrap();
        let mut events = events;
        build_day_timeline(&mut events, day(), &HashMap::new(), now, seed)
    }

    /// Firefox 09:00–09:10, Firefox 09:45–10:15 (hour-crossing),
    /// Code 10:20–open; now = 10:30.
    fn sample() -> DayTimeline {
        build(
            vec![
                row(EventType::Focus, at(540), "org.mozilla.Firefox"),
                row(EventType::Unfocus, at(550), "org.mozilla.Firefox"),
                row(EventType::Focus, at(585), "org.mozilla.Firefox"),
                row(EventType::Unfocus, at(615), "org.mozilla.Firefox"),
                row(EventType::Focus, at(620), "com.Code.App"),
            ],
            at(630),
            None,
        )
    }

    fn key(timeline: &DayTimeline, app: &str, start_min: i64) -> BlockKey {
        BlockKey {
            date: timeline.date,
            app_class: app.to_string(),
            start_ms: at(start_min),
        }
    }

    // Given a block spanning the 10:00 hour boundary
    // When its fragments in both hour buckets are resolved
    // Then both resolve to the same whole block, and a gap fragment
    // resolves to nothing.
    #[test]
    fn hour_crossing_fragments_resolve_to_owning_block() {
        let tl = sample();
        let frag_9 = tl.buckets[9]
            .fragments
            .iter()
            .find(|f| f.app_class == "org.mozilla.Firefox" && f.block_start_ms == at(585))
            .expect("hour-9 fragment of the crossing block");
        assert_eq!(frag_9.block_start_ms, at(585));
        let block_9 = block_for_fragment(&tl, frag_9).expect("hour-9 fragment resolves");
        assert_eq!(block_9.start.timestamp_millis(), at(585));

        let frag_10 = tl.buckets[10]
            .fragments
            .iter()
            .find(|f| f.app_class == "org.mozilla.Firefox")
            .expect("hour-10 fragment");
        let block_10 = block_for_fragment(&tl, frag_10).expect("hour-10 fragment resolves");
        assert_eq!(block_10.start.timestamp_millis(), at(585));
        assert_eq!(block_10.end.unwrap().timestamp_millis(), at(615));

        let gap = tl.buckets[9]
            .fragments
            .iter()
            .find(|f| f.is_gap)
            .expect("gap fragment");
        assert!(block_for_fragment(&tl, gap).is_none());
    }

    // Given a 2400px track (100px/hour)
    // When the pointer is inside a segment, within tolerance of its
    // edge, or beyond tolerance over a gap
    // Then it resolves to that segment, snaps, or resolves to nothing.
    #[test]
    fn block_at_x_resolves_inside_snap_and_gap() {
        let tl = sample();
        // Firefox 09:45 starts at 975px; 09:00 block spans 900–916.7px.
        let inside = block_at_x_px(&tl, 905.0, 2400.0, HIT_TOLERANCE_PX).unwrap();
        assert_eq!(inside, key(&tl, "org.mozilla.Firefox", 540));

        // 4px before the 09:00 block start: within the 6px tolerance.
        let snapped = block_at_x_px(&tl, 896.0, 2400.0, HIT_TOLERANCE_PX).unwrap();
        assert_eq!(snapped, key(&tl, "org.mozilla.Firefox", 540));

        // 30px before it (over the pre-first-event gap): beyond tolerance.
        assert!(block_at_x_px(&tl, 870.0, 2400.0, HIT_TOLERANCE_PX).is_none());

        // 20px after the 09:10 block end, inside the gap before 09:45.
        assert!(block_at_x_px(&tl, 937.0, 2400.0, HIT_TOLERANCE_PX).is_none());
    }

    // Given two tiny segments 2 minutes apart
    // When the pointer sits between them, nearer one centre
    // Then the nearest centre wins.
    #[test]
    fn block_at_x_nearest_centre_wins_in_cluster() {
        let tl = build(
            vec![
                row(EventType::Focus, at(600), "app.a"),
                row(EventType::Unfocus, at(602), "app.a"),
                row(EventType::Focus, at(604), "app.b"),
                row(EventType::Unfocus, at(606), "app.b"),
            ],
            at(630),
            None,
        );
        // 100px/hour: a = 1000–1003.3px (centre 1001.7), b = 1006.7–1010px.
        let near_b = block_at_x_px(&tl, 1006.0, 2400.0, HIT_TOLERANCE_PX).unwrap();
        assert_eq!(near_b, key(&tl, "app.b", 604));
        let near_a = block_at_x_px(&tl, 1005.0, 2400.0, HIT_TOLERANCE_PX).unwrap();
        assert_eq!(near_a.app_class, "app.a");
    }

    // Given a long block and a tiny block just past its end
    // When the pointer is inside the long block but nearer the tiny
    // block's centre (within snap tolerance of it)
    // Then the containing block wins — centre ranking applies only
    // among non-containing snap candidates.
    #[test]
    fn block_at_x_containing_block_beats_nearer_centred_neighbour() {
        let tl = build(
            vec![
                row(EventType::Focus, at(585), "app.long"),
                row(EventType::Unfocus, at(615), "app.long"),
                row(EventType::Focus, at(617), "app.tiny"),
                row(EventType::Unfocus, at(619), "app.tiny"),
            ],
            at(630),
            None,
        );
        // 100px/hour: long = 975–1025px (centre 1000), tiny =
        // 1028.3–1031.7px (centre 1030). x=1024 is inside long and
        // 6px from tiny's centre — tiny would win on centre distance
        // alone, but containment ranks first.
        let hit = block_at_x_px(&tl, 1024.0, 2400.0, HIT_TOLERANCE_PX).unwrap();
        assert_eq!(hit, key(&tl, "app.long", 585));
    }

    // Given same-app blocks including an hour-crossing block and an
    // intervening gap
    // When aggregated for that app
    // Then total sums block durations only and count is the block
    // count (the crossing block counts once).
    #[test]
    fn aggregate_sums_same_app_blocks_excluding_gaps() {
        let tl = sample();
        let agg = aggregate_for_app(&tl, "org.mozilla.Firefox");
        assert_eq!(agg.focused_times, 2);
        assert_eq!(agg.total_millis, 10 * 60_000 + 30 * 60_000);

        // Open Code block resolves its end to the stored build `now`.
        let code = aggregate_for_app(&tl, "com.Code.App");
        assert_eq!(code.focused_times, 1);
        assert_eq!(code.total_millis, 10 * 60_000);
    }

    // Given a seeded cross-midnight continuation (focus before midnight,
    // closed 10 minutes into the day)
    // When aggregated
    // Then it counts once with only its in-day duration.
    #[test]
    fn aggregate_counts_seeded_block_once_in_day_share() {
        let seed = Some((
            DAY - 3_600_000,
            AppClass::new("org.mozilla.Firefox").unwrap(),
        ));
        let tl = build(
            vec![row(EventType::Unfocus, at(10), "org.mozilla.Firefox")],
            at(630),
            seed,
        );
        let agg = aggregate_for_app(&tl, "org.mozilla.Firefox");
        assert_eq!(agg.focused_times, 1);
        assert_eq!(agg.total_millis, 10 * 60_000);
        assert_eq!(tl.blocks[0].start.timestamp_millis(), DAY);
    }

    // Given hover preview over a pin
    // When the pointer leaves
    // Then the pin reverts to active; clicking another interval moves
    // the pin; each clear path (re-click pinned, gap click, Esc)
    // removes it.
    #[test]
    fn selection_preview_pin_and_clear_transitions() {
        let tl = sample();
        let firefox = key(&tl, "org.mozilla.Firefox", 540);
        let code = key(&tl, "com.Code.App", 620);
        let mut sel = IntervalSelection::default();

        // Hover previews.
        assert!(sel.set_preview(Some(firefox.clone())));
        assert_eq!(sel.active(), Some(&firefox));
        // Re-hovering the same block is not a change (no repaint storm).
        assert!(!sel.set_preview(Some(firefox.clone())));

        // Click pins; leaving the track reverts to the pin.
        assert!(sel.click(Some(firefox.clone())));
        assert!(sel.set_preview(None));
        assert_eq!(sel.active(), Some(&firefox));

        // Preview over pin, then revert on leave.
        assert!(sel.set_preview(Some(code.clone())));
        assert_eq!(sel.active(), Some(&code));
        assert!(sel.set_preview(None));
        assert_eq!(sel.active(), Some(&firefox));

        // Clicking another interval moves the pin.
        assert!(sel.click(Some(code.clone())));
        assert_eq!(sel.pinned(), Some(&code));

        // Esc clears the pin but a live preview survives.
        assert!(sel.set_preview(Some(firefox.clone())));
        assert!(sel.clear_pinned());
        assert_eq!(sel.pinned(), None);
        assert_eq!(sel.active(), Some(&firefox));
        assert!(!sel.clear_pinned());

        // Re-click pinned clears the pin (preview persists while hovered).
        assert!(sel.click(Some(code.clone())));
        assert_eq!(sel.pinned(), Some(&code));
        assert!(sel.click(Some(code.clone())));
        assert_eq!(sel.pinned(), None);
        assert_eq!(sel.active(), Some(&firefox));

        // Gap click clears the pin.
        assert!(sel.click(Some(code.clone())));
        assert!(sel.click(None));
        assert_eq!(sel.pinned(), None);
    }

    // Given a hover preview (with and without a pin underneath)
    // When the pointer leaves the timeline component entirely
    // (the leave event maps to `set_preview(None)`)
    // Then the preview clears immediately — no gap hover needed —
    // and a pin underneath survives untouched.
    #[test]
    fn mouse_leave_clears_preview_and_keeps_pin() {
        let tl = sample();
        let firefox = key(&tl, "org.mozilla.Firefox", 540);
        let code = key(&tl, "com.Code.App", 620);
        let mut sel = IntervalSelection::default();

        // Leave with no pin: popup/highlight fully clear.
        sel.set_preview(Some(firefox.clone()));
        assert!(sel.set_preview(None));
        assert_eq!(sel.active(), None);

        // Leave over a pin: preview ends, pin keeps driving.
        sel.click(Some(firefox.clone()));
        sel.set_preview(Some(code.clone()));
        assert_eq!(sel.active(), Some(&code));
        assert!(sel.set_preview(None));
        assert_eq!(sel.active(), Some(&firefox));
        assert_eq!(sel.pinned(), Some(&firefox));
    }

    // Given a pinned/previewed block
    // When the timeline republishes with the same block (later `now`)
    // Then the selection re-matches and aggregates advance; when the
    // block vanishes or its day leaves scope, the slot clears.
    #[test]
    fn selection_refresh_rematches_and_clears_vanished() {
        let tl = sample();
        let firefox = key(&tl, "org.mozilla.Firefox", 540);
        let code = key(&tl, "com.Code.App", 620);
        let mut sel = IntervalSelection::default();
        sel.click(Some(firefox.clone()));
        sel.set_preview(Some(code.clone()));

        // Republished with a later `now`: open Code block grew by 10m.
        let later = build(
            vec![
                row(EventType::Focus, at(540), "org.mozilla.Firefox"),
                row(EventType::Unfocus, at(550), "org.mozilla.Firefox"),
                row(EventType::Focus, at(585), "org.mozilla.Firefox"),
                row(EventType::Unfocus, at(615), "org.mozilla.Firefox"),
                row(EventType::Focus, at(620), "com.Code.App"),
            ],
            at(640),
            None,
        );
        assert!(!sel.refresh(&[&later]));
        assert_eq!(sel.active(), Some(&code));
        assert_eq!(
            aggregate_for_app(&later, "com.Code.App").total_millis,
            20 * 60_000
        );

        // Firefox vanishes from the republished timeline: pin clears,
        // preview (Code, still present) survives.
        let shrunk = build(
            vec![row(EventType::Focus, at(620), "com.Code.App")],
            at(640),
            None,
        );
        assert!(sel.refresh(&[&shrunk]));
        assert_eq!(sel.pinned(), None);
        assert_eq!(sel.active(), Some(&code));

        // Day leaves scope entirely: preview clears too.
        assert!(sel.refresh(&[]));
        assert_eq!(sel.active(), None);
    }

    // Given fragments of two apps
    // When a highlight app is active
    // Then same-app fragments paint full opacity and others dim;
    // with no selection everything paints at the base alpha.
    #[test]
    fn fragment_alpha_highlights_same_app_only() {
        let tl = sample();
        let firefox = tl.buckets[10]
            .fragments
            .iter()
            .find(|f| f.app_class == "org.mozilla.Firefox")
            .unwrap();
        let code = tl.buckets[10]
            .fragments
            .iter()
            .find(|f| f.app_class == "com.Code.App")
            .unwrap();
        assert_eq!(fragment_alpha(firefox, None), 0.75);
        assert_eq!(fragment_alpha(code, None), 0.75);
        assert_eq!(fragment_alpha(firefox, Some("org.mozilla.Firefox")), 1.0);
        assert_eq!(fragment_alpha(code, Some("org.mozilla.Firefox")), 0.25);
    }

    // Given an open block
    // When the popup is built
    // Then it shows the stored-now end, the ongoing label, and the
    // per-day aggregate line.
    #[test]
    fn popup_for_open_block_shows_range_ongoing_and_aggregate() {
        let tl = sample();
        let code = key(&tl, "com.Code.App", 620);
        let popup = popup_for(&tl, &code, "Today").expect("popup");
        assert_eq!(popup.display_name, "com.Code.App");
        assert_eq!(popup.range_line, "10:20–10:30 · 10m · ongoing");
        assert_eq!(popup.aggregate_line, "Today: 10m · focused 1 times");

        let firefox = key(&tl, "org.mozilla.Firefox", 585);
        let popup = popup_for(&tl, &firefox, "2025-06-01").expect("popup");
        assert_eq!(popup.range_line, "09:45–10:15 · 30m");
        assert_eq!(popup.aggregate_line, "2025-06-01: 40m · focused 2 times");

        // A key from another day (or a gap) has no popup in this timeline.
        let alien = BlockKey {
            date: day() + chrono::Days::new(1),
            ..code
        };
        assert!(popup_for(&tl, &alien, "Today").is_none());
    }
}
