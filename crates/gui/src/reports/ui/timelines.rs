//! `ReportsTimelineView` entity — owns the stacked day-timeline rows:
//! the timeline Arcs, the hover/pin selection, and the per-day track
//! interaction state (painted bounds, focus handles, element ids).
//!
//! Created once by `ReportsScreen`; VM publishes push new timelines
//! via `set_timelines` (notify only on actual change), and row
//! hover/leave/press/Escape events notify this entity only — never
//! the whole reports screen.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::*;
use gpui_component::v_flex;

use crate::dashboard::{
    BlockKey, BlockKeyHandler, BlockLeaveHandler, DayTimeline, DayTimelineRow, IntervalSelection,
    TimelineTrackInteraction, TrackBoundsCell, new_track_bounds_cell,
};

pub struct ReportsTimelineView {
    timelines: Vec<Arc<DayTimeline>>,
    /// Hover/pin selection for the stacked rows (one active key at a
    /// time; highlight/popup scope to its own day).
    selection: IntervalSelection,
    /// Per-day last painted track bounds for pointer hit-testing.
    /// Rebuilt on sync, retaining cells for days that stay in scope.
    track_bounds: Rc<HashMap<chrono::NaiveDate, TrackBoundsCell>>,
    /// Per-day track focus handles (Escape clears the pin).
    track_focus: Rc<HashMap<chrono::NaiveDate, FocusHandle>>,
    /// Per-day track element ids, built once when a day enters scope
    /// (retained like the bounds/focus maps) so render clones a
    /// `SharedString` instead of formatting per row per render.
    track_ids: Rc<HashMap<chrono::NaiveDate, SharedString>>,
    /// Focus fallback for a row whose day has no handle yet (rows only
    /// render after a sync, which populates `track_focus`).
    track_focus_fallback: FocusHandle,
}

impl ReportsTimelineView {
    pub(crate) fn new(cx: &mut Context<'_, Self>) -> Self {
        Self {
            timelines: Vec::new(),
            selection: IntervalSelection::default(),
            track_bounds: Rc::new(HashMap::new()),
            track_focus: Rc::new(HashMap::new()),
            track_ids: Rc::new(HashMap::new()),
            track_focus_fallback: cx.focus_handle(),
        }
    }

    /// Push republished day timelines (outside render): live
    /// re-match the selection against them, retain/create per-day
    /// interaction cells, and notify self only when the timelines
    /// (len or per-index Arc) or the selection actually changed.
    pub(crate) fn set_timelines(
        &mut self,
        timelines: Vec<Arc<DayTimeline>>,
        cx: &mut Context<'_, Self>,
    ) {
        let changed = self.timelines.len() != timelines.len()
            || self
                .timelines
                .iter()
                .zip(&timelines)
                .any(|(old, new)| !Arc::ptr_eq(old, new));
        self.timelines = timelines;

        // Live re-match against the republished day timelines: slots
        // whose block vanished (or whose day left the range) clear.
        let scope: Vec<&DayTimeline> = self.timelines.iter().map(|tl| tl.as_ref()).collect();
        let selection_changed = self.selection.refresh(&scope);

        // Per-day track interaction state: retain cells/handles for
        // days staying in scope (painted bounds survive a refresh),
        // drop departed days, create fresh state for new days.
        let dates: Vec<chrono::NaiveDate> = self.timelines.iter().map(|tl| tl.date).collect();
        // COW: a map clones only if a previous render tree still
        // shares its handle; retained cells/handles/ids carry over.
        let track_bounds = Rc::make_mut(&mut self.track_bounds);
        let track_focus = Rc::make_mut(&mut self.track_focus);
        let track_ids = Rc::make_mut(&mut self.track_ids);
        track_bounds.retain(|date, _| dates.contains(date));
        track_focus.retain(|date, _| dates.contains(date));
        track_ids.retain(|date, _| dates.contains(date));
        for date in dates {
            track_bounds
                .entry(date)
                .or_insert_with(new_track_bounds_cell);
            track_focus.entry(date).or_insert_with(|| cx.focus_handle());
            track_ids
                .entry(date)
                .or_insert_with(|| SharedString::from(format!("timeline-track-reports-{date}")));
        }

        if changed || selection_changed {
            cx.notify();
        }
    }

    /// Timeline hover event (outside render): preview the resolved
    /// block, or end the preview over a gap / on leave.
    fn set_timeline_preview(&mut self, key: Option<BlockKey>, cx: &mut Context<'_, Self>) {
        if self.selection.set_preview(key) {
            cx.notify();
        }
    }

    /// Timeline mouse-leave (outside render): end the hover preview
    /// only when it belongs to the day whose track was left (a stale
    /// leave must not clear a newer row's preview); a pin survives.
    fn leave_timeline(&mut self, date: chrono::NaiveDate, cx: &mut Context<'_, Self>) {
        if self.selection.clear_preview_for_date(date) {
            cx.notify();
        }
    }

    /// Timeline press event (outside render): pin the resolved block
    /// (re-click pinned or gap press clears; another block moves it).
    fn press_timeline_block(&mut self, key: Option<BlockKey>, cx: &mut Context<'_, Self>) {
        if self.selection.click(key) {
            cx.notify();
        }
    }

    /// Escape on a focused track: clear the pin.
    fn clear_timeline_pin(&mut self, cx: &mut Context<'_, Self>) {
        if self.selection.clear_pinned() {
            cx.notify();
        }
    }
}

impl Render for ReportsTimelineView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        // Timeline row handlers capture only this entity's weak
        // handle, so one shared set is built per render and cloned
        // per row (up to 90) instead of allocating fresh closures
        // per row.
        let hover_view = cx.weak_entity();
        let on_timeline_hover: BlockKeyHandler = Arc::new(move |key, app| {
            if let Some(view) = hover_view.upgrade() {
                view.update(app, |view, cx| view.set_timeline_preview(key, cx));
            }
        });
        let leave_view = cx.weak_entity();
        let on_timeline_leave: BlockLeaveHandler = Arc::new(move |date, app| {
            if let Some(view) = leave_view.upgrade() {
                view.update(app, |view, cx| view.leave_timeline(date, cx));
            }
        });
        let press_view = cx.weak_entity();
        let on_timeline_press: BlockKeyHandler = Arc::new(move |key, app| {
            if let Some(view) = press_view.upgrade() {
                view.update(app, |view, cx| view.press_timeline_block(key, cx));
            }
        });
        let escape_view = cx.weak_entity();
        let on_timeline_escape: Arc<dyn Fn(&mut App)> = Arc::new(move |app| {
            if let Some(view) = escape_view.upgrade() {
                view.update(app, |view, cx| view.clear_timeline_pin(cx));
            }
        });

        // Hoisted once: only the row whose date matches the active key
        // clones it; DayTimelineRow's track render ignores foreign-date
        // keys (date filter in dashboard/ui/charts.rs), so non-matching
        // rows receive the same `None` they would have filtered to.
        let active = self.selection.active();

        v_flex().gap_2().children(
            // Storage is ascending; presentation is newest-first.
            self.timelines
                .iter()
                .rev()
                .map(|tl| {
                    RenderOnce::render(
                        DayTimelineRow {
                            timeline: tl.clone(),
                            active: active.filter(|key| key.date == tl.date).cloned(),
                            interaction: TimelineTrackInteraction {
                                element_id: self.track_ids.get(&tl.date).cloned().unwrap_or_else(
                                    || format!("timeline-track-reports-{}", tl.date).into(),
                                ),
                                bounds: self
                                    .track_bounds
                                    .get(&tl.date)
                                    .cloned()
                                    .unwrap_or_else(new_track_bounds_cell),
                                focus_handle: self
                                    .track_focus
                                    .get(&tl.date)
                                    .cloned()
                                    .unwrap_or_else(|| self.track_focus_fallback.clone()),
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
    }
}
