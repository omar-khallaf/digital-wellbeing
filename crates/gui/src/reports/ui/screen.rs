//! `ReportsScreen` entity — owns everything reports: the latest
//! [`ReportsViewModel`], the apps/domains/titles list entities, the
//! daily-bar chart entity, the custom-range `DatePicker` (+ its
//! subscription), the shared selected-range handle, the refresh
//! sender, and the watch-receiver task that feeds them.
//!
//! Created once at window setup; VM publishes update this entity only
//! (`apply_vm` + its own `cx.notify()`), so reports traffic never
//! repaints the shell or sibling screens. Range selections write the
//! same `Arc<RwLock<DateRange>>` the reports flow task reads, then
//! nudge that flow through the retained broadcast sender.
//!
//! [`ReportsViewModel`]: crate::reports::ReportsViewModel

use std::sync::Arc;

use gpui::prelude::*;
use gpui::*;
use gpui_component::ActiveTheme;
use gpui_component::calendar::Date;
use gpui_component::date_picker::{DatePickerEvent, DatePickerState};
use gpui_component::list::ListState;
use gpui_component::v_flex;
use tokio::sync::{RwLock, broadcast, watch};
use wellbeing_core::DateRange;

use crate::chart::DailyBarChartView;
use crate::components::{
    AppEntryView, DomainEntryView, RepAppsDelegate, RepDomainsDelegate, RepTitlesDelegate,
    TitleEntryView,
};

use super::super::domain::{DailyBar, ReportsViewModel};
use super::ReportsView;

pub struct ReportsScreen {
    vm: Option<Arc<ReportsViewModel>>,
    apps_list: Entity<ListState<RepAppsDelegate>>,
    domains_list: Entity<ListState<RepDomainsDelegate>>,
    titles_list: Entity<ListState<RepTitlesDelegate>>,
    daily_bar_view: Entity<DailyBarChartView<DailyBar>>,
    date_picker: Entity<DatePickerState>,
    _date_picker_sub: Subscription,
    /// Whether the Custom picker row is shown (preset row otherwise).
    show_custom_range: bool,
    /// Complete custom range reported by the picker, awaiting Apply.
    /// `None` (no selection yet, or picker cleared) disables Apply.
    pending_range: Option<DateRange>,
    /// Same handle the reports flow task reads on each fetch; written
    /// only here (preset / custom Apply / Custom-exit reset).
    selected_range: Arc<RwLock<DateRange>>,
    /// Manual-refresh trigger for the reports flow task; retained so
    /// range changes and tab activation can nudge a refetch.
    reports_refresh_tx: broadcast::Sender<()>,
    /// Stored receiver task: dropping the screen cancels it.
    _vm_task: Task<()>,
}

impl ReportsScreen {
    pub fn new(
        mut rx: watch::Receiver<Option<Arc<ReportsViewModel>>>,
        selected_range: Arc<RwLock<DateRange>>,
        reports_refresh_tx: broadcast::Sender<()>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let apps_list =
            cx.new(|cx| ListState::new(RepAppsDelegate::new(Arc::new(Vec::new())), window, cx));
        let domains_list =
            cx.new(|cx| ListState::new(RepDomainsDelegate::new(Arc::new(Vec::new())), window, cx));
        let titles_list =
            cx.new(|cx| ListState::new(RepTitlesDelegate::new(Arc::new(Vec::new())), window, cx));
        let daily_bar_view = cx.new(|_| DailyBarChartView { data: Vec::new() });

        // Calendar selection emits `Change` only for complete ranges
        // (pinned-rev `emit_change` gates on `is_complete()`), so a
        // complete selection is stored as a pending range and applied
        // via the selector's Apply button — never auto-applied
        // mid-selection. `clean()` bypasses that gate with an empty
        // range, so any incomplete `Change` clears the pending range
        // (disabling Apply).
        let date_picker = cx.new(|cx| DatePickerState::range(window, cx).date_format("%Y-%m-%d"));
        let _date_picker_sub = cx.subscribe(
            &date_picker,
            |this: &mut ReportsScreen, _picker, event: &DatePickerEvent, cx| {
                this.on_picker_change(event, cx);
            },
        );

        // Watch receiver lives on this entity: `cx.spawn` hands the
        // closure a `WeakEntity<Self>`; each publish becomes one
        // `apply_vm` update (pointer-identity gate inside) whose
        // `cx.notify()` scopes to this screen only.
        let _vm_task = cx.spawn(async move |this, cx| {
            while tokio::task::unconstrained(rx.changed()).await.is_ok() {
                let vm = rx.borrow_and_update().clone();
                let _ = this.update(cx, |screen, cx| screen.apply_vm(vm, cx));
            }
        });

        Self {
            vm: None,
            apps_list,
            domains_list,
            titles_list,
            daily_bar_view,
            date_picker,
            _date_picker_sub,
            show_custom_range: false,
            pending_range: None,
            selected_range,
            reports_refresh_tx,
            _vm_task,
        }
    }

    /// Nudge the reports flow to refetch (tab activation catch-up from
    /// the shell; flows defer fetches while this screen is hidden).
    pub(crate) fn request_refresh(&self) {
        let _ = self.reports_refresh_tx.send(());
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
        let was_custom = self.show_custom_range;
        self.show_custom_range = !was_custom;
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
        self.write_selected_range(range);
        self.request_refresh();
        self.show_custom_range = false;
        self.pending_range = None;
        cx.notify();
    }

    fn write_selected_range(&self, range: DateRange) {
        if let Ok(mut guard) = self.selected_range.try_write() {
            *guard = range;
        }
    }

    fn on_picker_change(&mut self, event: &DatePickerEvent, cx: &mut Context<'_, Self>) {
        let DatePickerEvent::Change(value) = event;
        self.pending_range = pending_range(value.date());
        cx.notify();
    }

    /// Replace the current VM (pointer-identity gated) and push it into
    /// the lists/chart entities. Runs inside `entity.update` from the
    /// receiver task — never from render.
    fn apply_vm(&mut self, vm: Option<Arc<ReportsViewModel>>, cx: &mut Context<'_, Self>) {
        let changed = match (&self.vm, &vm) {
            (Some(prev), Some(next)) => !Arc::ptr_eq(prev, next),
            (None, None) => false,
            _ => true,
        };
        if !changed {
            return;
        }
        self.vm = vm;
        self.sync_reports(cx);
        cx.notify();
    }

    /// Push reports VM lists/bar data into their delegates/chart entity.
    /// Called from `apply_vm` only, when the payload Arc changed.
    fn sync_reports(&mut self, cx: &mut Context<'_, Self>) {
        let Some(ref vm) = self.vm else {
            return;
        };
        let entries: Arc<Vec<AppEntryView>> = Arc::new(
            vm.app_list
                .iter()
                .map(|e| AppEntryView {
                    rank: e.rank,
                    display_name: e.display_name.clone(),
                    total_millis: e.total_millis,
                    percentage: e.percentage,
                    dot_color: None,
                    badge: None,
                })
                .collect(),
        );
        self.apps_list.update(cx, |state, _| {
            state.delegate_mut().items = entries;
        });

        let entries: Arc<Vec<DomainEntryView>> = Arc::new(
            vm.domain_list
                .iter()
                .map(|e| DomainEntryView {
                    rank: e.rank,
                    domain: e.domain.clone(),
                    total_millis: e.total_millis,
                    percentage: e.percentage,
                })
                .collect(),
        );
        self.domains_list.update(cx, |state, _| {
            state.delegate_mut().items = entries;
        });

        let entries: Arc<Vec<TitleEntryView>> = Arc::new(
            vm.title_list
                .iter()
                .map(|e| TitleEntryView {
                    rank: e.rank,
                    app_class: e.app_class.clone(),
                    title: e.title.clone(),
                    total_millis: e.total_millis,
                    percentage: e.percentage,
                })
                .collect(),
        );
        self.titles_list.update(cx, |state, _| {
            state.delegate_mut().items = entries;
        });

        let data = vm.bar_chart.clone();
        self.daily_bar_view.update(cx, |state, cx| {
            state.data = data;
            cx.notify();
        });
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

impl Render for ReportsScreen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        match &self.vm {
            Some(vm) => RenderOnce::render(
                ReportsView {
                    vm: vm.clone(),
                    apps_list: self.apps_list.clone(),
                    domains_list: self.domains_list.clone(),
                    titles_list: self.titles_list.clone(),
                    daily_bar_view: self.daily_bar_view.clone(),
                    date_picker: self.date_picker.clone(),
                    show_custom: self.show_custom_range,
                    apply_enabled: self.pending_range.is_some(),
                    screen: cx.weak_entity(),
                },
                window,
                cx,
            )
            .into_any_element(),
            None => v_flex()
                .h_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted)
                        .child("Loading..."),
                )
                .into_any_element(),
        }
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
