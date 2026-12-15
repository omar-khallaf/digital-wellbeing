//! `RangeSelectorState` entity — owns the date-range selector state:
//! the custom-range `DatePicker` (+ its subscription), whether the
//! Custom picker row is shown, the pending picker range awaiting
//! Apply, and the last VM-published selected range.
//!
//! Created once by `ReportsScreen`. Preset/Apply clicks and
//! picker `Change` events notify this entity only; the side effects
//! (write the flow-shared range, nudge a refetch) are unchanged and
//! new data arrives back through the VM.

use std::sync::Arc;

use gpui::prelude::*;
use gpui::*;
use gpui_component::calendar::Date;
use gpui_component::date_picker::{DatePickerEvent, DatePickerState};
use tokio::sync::{RwLock, broadcast};
use wellbeing_core::DateRange;

use crate::components::TimeRangeSelector;

pub struct RangeSelectorState {
    date_picker: Entity<DatePickerState>,
    _date_picker_sub: Subscription,
    /// Whether the Custom picker row is shown (preset row otherwise).
    show_custom: bool,
    /// Complete custom range reported by the picker, awaiting Apply.
    /// `None` (no selection yet, or picker cleared) disables Apply.
    pending_range: Option<DateRange>,
    /// Last VM-published selected range (drives the preset tab
    /// highlight); updated only via `set_selected`.
    selected: DateRange,
    /// Same handle the reports flow task reads on each fetch; written
    /// only here (preset / custom Apply / Custom-exit reset).
    selected_range: Arc<RwLock<DateRange>>,
    /// Manual-refresh trigger for the reports flow task; retained so
    /// range changes can nudge a refetch.
    reports_refresh_tx: broadcast::Sender<()>,
}

impl RangeSelectorState {
    pub(crate) fn new(
        selected_range: Arc<RwLock<DateRange>>,
        reports_refresh_tx: broadcast::Sender<()>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        // Calendar selection emits `Change` only for complete ranges
        // (pinned-rev `emit_change` gates on `is_complete()`), so a
        // complete selection is stored as a pending range and applied
        // via the selector's Apply button — never auto-applied
        // mid-selection. `clean()` bypasses that gate with an empty
        // range, so any incomplete `Change` clears the pending range
        // (disabling Apply).
        let date_picker = cx.new(|cx| DatePickerState::range(window, cx).date_format("%Y-%m-%d"));
        let _date_picker_sub = cx.subscribe(&date_picker, |this: &mut Self, _picker, event, cx| {
            this.on_picker_change(event, cx);
        });

        // Seed the highlight from the shared range (single owner of the
        // initial value); the first VM publish overwrites it before the
        // selector can render (`LoadingState` gate), so the 7-day
        // fallback only covers a contended lock at construction.
        let selected = selected_range
            .try_read()
            .map(|guard| *guard)
            .unwrap_or_else(|_| DateRange::last_n_days(7));

        Self {
            date_picker,
            _date_picker_sub,
            show_custom: false,
            pending_range: None,
            selected,
            selected_range,
            reports_refresh_tx,
        }
    }

    /// VM publish (outside render): adopt the published range for the
    /// preset-tab highlight; notify self only on actual change.
    pub(crate) fn set_selected(&mut self, range: DateRange, cx: &mut Context<'_, Self>) {
        if self.selected != range {
            self.selected = range;
            cx.notify();
        }
    }

    /// Preset click: adopt `range` immediately and leave Custom mode.
    pub(crate) fn select_preset(&mut self, range: DateRange, cx: &mut Context<'_, Self>) {
        self.apply_range(range, cx);
    }

    /// Apply click: adopt the pending picker range, if one is complete.
    pub(crate) fn apply_custom_range(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(range) = self.pending_range {
            self.apply_range(range, cx);
        }
    }

    /// Custom-tab click: flip the picker row. Leaving Custom via this
    /// toggle resets the range to the 7-day preset and refetches.
    pub(crate) fn toggle_custom(&mut self, cx: &mut Context<'_, Self>) {
        let was_custom = self.show_custom;
        self.show_custom = !was_custom;
        self.pending_range = None;
        if was_custom {
            self.write_selected_range(DateRange::last_n_days(7));
            self.request_refresh();
        }
        cx.notify();
    }

    /// Shared range adoption for preset and custom-Apply clicks: write
    /// the flow-shared range, nudge a refetch, exit Custom mode.
    fn apply_range(&mut self, range: DateRange, cx: &mut Context<'_, Self>) {
        let changed = self.show_custom || self.pending_range.is_some() || self.selected != range;
        self.write_selected_range(range);
        self.request_refresh();
        self.show_custom = false;
        self.pending_range = None;
        if changed {
            cx.notify();
        }
    }

    fn write_selected_range(&self, range: DateRange) {
        if let Ok(mut guard) = self.selected_range.try_write() {
            *guard = range;
        }
    }

    fn request_refresh(&self) {
        let _ = self.reports_refresh_tx.send(());
    }

    fn on_picker_change(&mut self, event: &DatePickerEvent, cx: &mut Context<'_, Self>) {
        let DatePickerEvent::Change(value) = event;
        let pending = pending_range(value.date());
        if pending != self.pending_range {
            self.pending_range = pending;
            cx.notify();
        }
    }
}

/// Complete picker range → pending range (jiff→chrono at this boundary,
/// `start <= end` required); anything incomplete becomes `None`.
fn pending_range(date: Date) -> Option<DateRange> {
    match date {
        Date::Range(Some(start), Some(end)) => {
            match (
                crate::components::civil_to_naive(start),
                crate::components::civil_to_naive(end),
            ) {
                (Some(start), Some(end)) if start <= end => Some(DateRange { start, end }),
                _ => None,
            }
        }
        _ => None,
    }
}

impl Render for RangeSelectorState {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let preset_view = cx.weak_entity();
        let on_preset = move |range: DateRange, app: &mut App| {
            if let Some(view) = preset_view.upgrade() {
                view.update(app, |view, cx| view.select_preset(range, cx));
            }
        };
        let toggle_view = cx.weak_entity();
        let on_toggle_custom = move |app: &mut App| {
            if let Some(view) = toggle_view.upgrade() {
                view.update(app, |view, cx| view.toggle_custom(cx));
            }
        };
        let apply_view = cx.weak_entity();
        let on_apply_custom = move |app: &mut App| {
            if let Some(view) = apply_view.upgrade() {
                view.update(app, |view, cx| view.apply_custom_range(cx));
            }
        };

        RenderOnce::render(
            TimeRangeSelector {
                selected: self.selected,
                show_custom: self.show_custom,
                date_picker: Some(self.date_picker.clone()),
                apply_enabled: self.pending_range.is_some(),
                on_change: Arc::new(on_preset),
                on_toggle_custom: Arc::new(on_toggle_custom),
                on_apply_custom: Arc::new(on_apply_custom),
            },
            window,
            cx,
        )
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::pending_range;
    use gpui_component::calendar::Date;
    use wellbeing_core::DateRange;

    fn day(year: i16, month: i8, day: i8) -> jiff::civil::Date {
        jiff::civil::date(year, month, day)
    }

    // Given a complete ordered picker range
    // When it is converted to a pending range
    // Then the pending range carries both days (Apply becomes enabled).
    #[test]
    fn complete_range_becomes_pending() {
        let date = Date::Range(Some(day(2026, 12, 4)), Some(day(2026, 12, 10)));
        let expected = DateRange {
            start: chrono::NaiveDate::from_ymd_opt(2026, 12, 4).unwrap(),
            end: chrono::NaiveDate::from_ymd_opt(2026, 12, 10).unwrap(),
        };
        assert_eq!(pending_range(date), Some(expected));
    }

    // Given an incomplete or reversed picker value (start-only, cleared,
    // or end before start)
    // When it is converted to a pending range
    // Then there is no pending range (Apply stays/becomes disabled).
    #[test]
    fn incomplete_or_reversed_range_is_not_pending() {
        assert_eq!(
            pending_range(Date::Range(Some(day(2026, 12, 4)), None)),
            None
        );
        assert_eq!(pending_range(Date::Range(None, None)), None);
        assert_eq!(
            pending_range(Date::Range(Some(day(2026, 12, 10)), Some(day(2026, 12, 4)))),
            None
        );
    }
}
