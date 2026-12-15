//! `DashboardScreen` entity — owns everything dashboard: the latest
//! [`DashboardViewModel`], all three `List` state entities, all three
//! pie-chart entities, and the watch-receiver task that feeds them.
//!
//! Created once at window setup; VM publishes update this entity only
//! (`apply_vm` + its own `cx.notify()`), so dashboard traffic never
//! repaints the shell or sibling screens.

use std::sync::Arc;

use gpui::prelude::*;
use gpui::*;
use gpui_component::list::ListState;
use tokio::sync::watch;

use crate::chart::PieChartView;
use crate::components::{
    AppBadge, AppEntryView, DashAppsDelegate, DashDomainsDelegate, DashTitlesDelegate,
    DomainEntryView, LoadingState, TitleEntryView,
};
use crate::theme::{color_from_str, danger, parse_hex};
use crate::vm_change::arc_payload_changed;

use super::super::domain::DashboardViewModel;
use super::super::selection::BlockKey;
use super::super::selection::IntervalSelection;
use super::DashboardView;
use super::charts::{TrackBoundsCell, new_track_bounds_cell};

pub struct DashboardScreen {
    vm: Option<Arc<DashboardViewModel>>,
    apps_list: Entity<ListState<DashAppsDelegate>>,
    titles_list: Entity<ListState<DashTitlesDelegate>>,
    domains_list: Entity<ListState<DashDomainsDelegate>>,
    pie_app_view: Entity<PieChartView>,
    pie_category_view: Entity<PieChartView>,
    pie_domain_view: Entity<PieChartView>,
    /// Day-timeline hover/pin selection (screen-owned: the VM is
    /// replaced wholesale on publish, this state re-matches instead).
    selection: IntervalSelection,
    /// Shared sidebar-pin flag (owned by `AppState`); the layout tier is
    /// derived fresh from it and the viewport width on every render.
    sidebar_pin: Arc<std::sync::atomic::AtomicU8>,
    /// Last painted track bounds for pointer hit-testing (see charts).
    track_bounds: TrackBoundsCell,
    track_focus: FocusHandle,
    /// Stored receiver task: dropping the screen cancels it.
    _vm_task: Task<()>,
}

impl DashboardScreen {
    pub fn new(
        mut rx: watch::Receiver<Option<Arc<DashboardViewModel>>>,
        sidebar_pin: Arc<std::sync::atomic::AtomicU8>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let apps_list =
            cx.new(|cx| ListState::new(DashAppsDelegate::new(Arc::new(Vec::new())), window, cx));
        let titles_list =
            cx.new(|cx| ListState::new(DashTitlesDelegate::new(Arc::new(Vec::new())), window, cx));
        let domains_list =
            cx.new(|cx| ListState::new(DashDomainsDelegate::new(Arc::new(Vec::new())), window, cx));
        let pie_app_view = cx.new(|_| PieChartView {
            id: "pie-by-app",
            slices: Vec::new(),
            emphasized_app_class: None,
        });
        let pie_category_view = cx.new(|_| PieChartView {
            id: "pie-by-category",
            slices: Vec::new(),
            emphasized_app_class: None,
        });
        let pie_domain_view = cx.new(|_| PieChartView {
            id: "pie-by-domain",
            slices: Vec::new(),
            emphasized_app_class: None,
        });
        let track_focus = cx.focus_handle();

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
            titles_list,
            domains_list,
            pie_app_view,
            pie_category_view,
            pie_domain_view,
            selection: IntervalSelection::default(),
            sidebar_pin,
            track_bounds: new_track_bounds_cell(),
            track_focus,
            _vm_task,
        }
    }

    /// Whether a browser bridge is registered (shell sidebar status reads
    /// this via observe; see `App`).
    pub(crate) fn bridge_connected(&self) -> bool {
        self.vm.as_ref().is_some_and(|vm| vm.bridge_connected)
    }

    /// Replace the current VM (pointer-identity gated) and push it into
    /// the lists/chart entities. Runs inside `entity.update` from the
    /// receiver task — never from render.
    fn apply_vm(&mut self, vm: Option<Arc<DashboardViewModel>>, cx: &mut Context<'_, Self>) {
        if !arc_payload_changed(&self.vm, &vm) {
            return;
        }
        self.vm = vm;
        // Live re-match: preview/pin survive only if their block still
        // exists in the republished day timeline (popup/aggregates then
        // read the new build's stored `now`).
        let scope: Vec<&crate::dashboard::DayTimeline> = self
            .vm
            .as_ref()
            .and_then(|vm| vm.day_timeline.as_deref())
            .into_iter()
            .collect();
        self.selection.refresh(&scope);
        self.sync_dashboard(cx);
        cx.notify();
    }

    /// Timeline hover event (outside render): preview the resolved
    /// block, or end the preview when the pointer is over a gap/left.
    pub(crate) fn set_timeline_preview(
        &mut self,
        key: Option<BlockKey>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.selection.set_preview(key) {
            self.sync_pie_emphasis(cx);
            cx.notify();
        }
    }

    /// Timeline mouse-leave (outside render): end the hover preview
    /// only when it belongs to the day whose track was left (a stale
    /// leave must not clear a newer row's preview); a pin survives.
    pub(crate) fn leave_timeline(&mut self, date: chrono::NaiveDate, cx: &mut Context<'_, Self>) {
        if self.selection.clear_preview_for_date(date) {
            self.sync_pie_emphasis(cx);
            cx.notify();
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
            self.sync_pie_emphasis(cx);
            cx.notify();
        }
    }

    /// Escape on the focused track: clear the pin.
    pub(crate) fn clear_timeline_pin(&mut self, cx: &mut Context<'_, Self>) {
        if self.selection.clear_pinned() {
            self.sync_pie_emphasis(cx);
            cx.notify();
        }
    }

    /// Push the selection's active app into the app-pie view: its slice
    /// emphasizes, others dim; an app folded into "Other" emphasizes
    /// nothing (see `resolve_pie_emphasis`).
    fn sync_pie_emphasis(&mut self, cx: &mut Context<'_, Self>) {
        let emphasized = self.vm.as_ref().map(|vm| {
            crate::chart::resolve_pie_emphasis(
                &vm.pie_app,
                self.selection.active().map(|k| k.app_class.as_str()),
            )
        });
        let emphasized = emphasized.flatten();
        self.pie_app_view.update(cx, |state, cx| {
            if state.emphasized_app_class != emphasized {
                state.emphasized_app_class = emphasized;
                cx.notify();
            }
        });
    }

    /// Push dashboard VM lists/pies into their delegates/chart entities.
    /// Called from `apply_vm` only, when the payload Arc changed.
    fn sync_dashboard(&mut self, cx: &mut Context<'_, Self>) {
        let Some(ref vm) = self.vm else {
            return;
        };
        let entries: Arc<Vec<AppEntryView>> = Arc::new(
            vm.top_apps
                .iter()
                .map(|e| {
                    let dot_color = e
                        .category_color
                        .as_deref()
                        .and_then(parse_hex)
                        .unwrap_or_else(|| {
                            color_from_str(if e.display_name.is_empty() {
                                &e.app_class
                            } else {
                                &e.display_name
                            })
                        });
                    AppEntryView {
                        rank: e.rank,
                        display_name: e.display_name.clone(),
                        total_millis: e.total_millis,
                        percentage: e.percentage,
                        dot_color: Some(dot_color),
                        badge: if e.is_blocked {
                            Some(AppBadge {
                                text: "BLOCKED".into(),
                                color: danger(cx),
                            })
                        } else {
                            None
                        },
                    }
                })
                .collect(),
        );
        self.apps_list.update(cx, |state, _| {
            state.delegate_mut().items = entries;
        });

        let entries: Arc<Vec<TitleEntryView>> = Arc::new(
            vm.top_titles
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

        let entries: Arc<Vec<DomainEntryView>> = Arc::new(
            vm.top_domains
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

        // Push pie data into the chart entities; each notifies only
        // its own subtree (kit hover repaints then stay chart-local).
        let slices = vm.pie_app.clone();
        self.pie_app_view.update(cx, |state, cx| {
            state.slices = slices;
            cx.notify();
        });
        let slices = vm.pie_category.clone();
        self.pie_category_view.update(cx, |state, cx| {
            state.slices = slices;
            cx.notify();
        });
        let slices = vm.pie_domain.clone();
        self.pie_domain_view.update(cx, |state, cx| {
            state.slices = slices;
            cx.notify();
        });

        // Selection emphasis follows the freshly pushed slices (and any
        // refresh re-match above).
        self.sync_pie_emphasis(cx);
    }
}

impl Render for DashboardScreen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let tier = crate::appshell::LayoutTier::resolve(
            window.viewport_size().width.as_f32(),
            crate::appshell::SidebarPin::load(&self.sidebar_pin),
        )
        .1;
        match &self.vm {
            Some(vm) => RenderOnce::render(
                DashboardView {
                    tier,
                    vm: vm.clone(),
                    apps_list: self.apps_list.clone(),
                    titles_list: self.titles_list.clone(),
                    domains_list: self.domains_list.clone(),
                    pie_app_view: self.pie_app_view.clone(),
                    pie_category_view: self.pie_category_view.clone(),
                    pie_domain_view: self.pie_domain_view.clone(),
                    screen: cx.weak_entity(),
                    selection: self.selection.clone(),
                    track_bounds: self.track_bounds.clone(),
                    track_focus: self.track_focus.clone(),
                },
                window,
                cx,
            )
            .into_any_element(),
            None => RenderOnce::render(LoadingState, window, cx).into_any_element(),
        }
    }
}
