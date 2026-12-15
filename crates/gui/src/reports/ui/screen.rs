//! `ReportsScreen` entity — owns the latest [`ReportsViewModel`],
//! the apps/domains/titles list entities, the daily-bar chart entity,
//! the range-selector entity, the day-timelines entity, its own
//! refresh-sender clone (for shell tab-activation nudges), and the
//! watch-receiver task that feeds them.
//!
//! Created once at window setup; VM publishes update this entity
//! (`apply_vm` + its own `cx.notify()` for the pill/list cards) and
//! push into the child entities (each notifying only itself, only on
//! actual change), so reports traffic never repaints the shell or
//! sibling screens. Range selections write the same
//! `Arc<RwLock<DateRange>>` the reports flow task reads, then nudge
//! that flow through the broadcast sender retained by the selector.
//!
//! [`ReportsViewModel`]: crate::reports::ReportsViewModel

use std::sync::Arc;

use gpui::prelude::*;
use gpui::*;
use gpui_component::list::ListState;
use tokio::sync::{RwLock, broadcast, watch};
use wellbeing_core::DateRange;

use crate::chart::DailyBarChartView;
use crate::components::{
    AppEntryView, DomainEntryView, LoadingState, RepAppsDelegate, RepDomainsDelegate,
    RepTitlesDelegate, TitleEntryView,
};
use crate::vm_change::arc_payload_changed;

use super::super::domain::{DailyBar, ReportsViewModel};
use super::ReportsView;
use super::range_selector::RangeSelectorState;
use super::timelines::ReportsTimelineView;

pub struct ReportsScreen {
    /// Shared sidebar-pin flag (owned by `AppState`); layout tier is
    /// derived fresh from it and the viewport width on every render.
    sidebar_pin: Arc<std::sync::atomic::AtomicU8>,
    vm: Option<Arc<ReportsViewModel>>,
    apps_list: Entity<ListState<RepAppsDelegate>>,
    domains_list: Entity<ListState<RepDomainsDelegate>>,
    titles_list: Entity<ListState<RepTitlesDelegate>>,
    daily_bar_view: Entity<DailyBarChartView<DailyBar>>,
    range_selector: Entity<RangeSelectorState>,
    timelines_view: Entity<ReportsTimelineView>,
    /// Manual-refresh trigger retained for shell tab-activation
    /// catch-up (`request_refresh` has no `cx`); the selector holds
    /// its own clone for range-change nudges.
    reports_refresh_tx: broadcast::Sender<()>,
    /// Stored receiver task: dropping the screen cancels it.
    _vm_task: Task<()>,
}

impl ReportsScreen {
    pub fn new(
        mut rx: watch::Receiver<Option<Arc<ReportsViewModel>>>,
        selected_range: Arc<RwLock<DateRange>>,
        reports_refresh_tx: broadcast::Sender<()>,
        sidebar_pin: Arc<std::sync::atomic::AtomicU8>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let apps_list =
            cx.new(|cx| ListState::new(RepAppsDelegate::new(Arc::new(Vec::new())), window, cx));
        let domains_list =
            cx.new(|cx| ListState::new(RepDomainsDelegate::new(Arc::new(Vec::new())), window, cx));
        let titles_list =
            cx.new(|cx| ListState::new(RepTitlesDelegate::new(Arc::new(Vec::new())), window, cx));
        let daily_bar_view = cx.new(|_| DailyBarChartView::new(sidebar_pin.clone()));

        let range_selector = cx.new(|cx| {
            RangeSelectorState::new(selected_range, reports_refresh_tx.clone(), window, cx)
        });
        let timelines_view = cx.new(ReportsTimelineView::new);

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
            sidebar_pin,
            vm: None,
            apps_list,
            domains_list,
            titles_list,
            daily_bar_view,
            range_selector,
            timelines_view,
            reports_refresh_tx,
            _vm_task,
        }
    }

    /// Nudge the reports flow to refetch (tab activation catch-up from
    /// the shell; flows defer fetches while this screen is hidden).
    pub(crate) fn request_refresh(&self) {
        let _ = self.reports_refresh_tx.send(());
    }

    /// Replace the current VM (pointer-identity gated) and push it into
    /// the lists/chart/timeline/selector entities. Runs inside
    /// `entity.update` from the receiver task — never from render.
    fn apply_vm(&mut self, vm: Option<Arc<ReportsViewModel>>, cx: &mut Context<'_, Self>) {
        if !arc_payload_changed(&self.vm, &vm) {
            return;
        }
        self.vm = vm;

        let timelines: Vec<Arc<crate::dashboard::DayTimeline>> = self
            .vm
            .as_ref()
            .map(|vm| vm.day_timelines.clone())
            .unwrap_or_default();
        self.timelines_view
            .update(cx, |view, cx| view.set_timelines(timelines, cx));

        if let Some(ref vm) = self.vm {
            let selected = vm.date_range;
            self.range_selector
                .update(cx, |selector, cx| selector.set_selected(selected, cx));
        }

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

        // The daily-bar embed is `.cached()` at a definite tier
        // height, so its entity must be notified whenever the pushed
        // data actually changes — and only then.
        let data = vm.bar_chart.clone();
        self.daily_bar_view.update(cx, |state, cx| {
            if state.data != data {
                state.data = data;
                cx.notify();
            }
        });
    }
}

impl Render for ReportsScreen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let tier = crate::appshell::LayoutTier::resolve(
            window.viewport_size().width.as_f32(),
            crate::appshell::SidebarPin::load(&self.sidebar_pin),
        )
        .1;
        match &self.vm {
            Some(vm) => RenderOnce::render(
                ReportsView {
                    tier,
                    vm: vm.clone(),
                    apps_list: self.apps_list.clone(),
                    domains_list: self.domains_list.clone(),
                    titles_list: self.titles_list.clone(),
                    daily_bar_view: self.daily_bar_view.clone(),
                    range_selector: self.range_selector.clone(),
                    timelines_view: self.timelines_view.clone(),
                },
                window,
                cx,
            )
            .into_any_element(),
            None => RenderOnce::render(LoadingState, window, cx).into_any_element(),
        }
    }
}
