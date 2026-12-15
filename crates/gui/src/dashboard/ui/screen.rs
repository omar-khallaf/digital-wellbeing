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
use super::DashboardView;
use super::charts::DashboardTimelineView;

pub struct DashboardScreen {
    vm: Option<Arc<DashboardViewModel>>,
    apps_list: Entity<ListState<DashAppsDelegate>>,
    titles_list: Entity<ListState<DashTitlesDelegate>>,
    domains_list: Entity<ListState<DashDomainsDelegate>>,
    pie_app_view: Entity<PieChartView>,
    pie_category_view: Entity<PieChartView>,
    pie_domain_view: Entity<PieChartView>,
    /// Day-timeline entity (owns timeline + hover/pin selection +
    /// track bounds/focus): timeline interactions notify only it,
    /// never this screen.
    timeline_view: Entity<DashboardTimelineView>,
    /// Shared sidebar-pin flag (owned by `AppState`); the layout tier is
    /// derived fresh from it and the viewport width on every render.
    sidebar_pin: Arc<std::sync::atomic::AtomicU8>,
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
        // The timeline entity reaches this screen through a weak
        // handle (pie emphasis sync upgrades it in the handler, never
        // in render). Captured before the timeline entity exists; the
        // reserved slot makes the handle valid as soon as construction
        // finishes (policies-screen precedent).
        let screen = cx.weak_entity();
        let timeline_view = cx.new(|cx| DashboardTimelineView::new(screen, cx));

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
            timeline_view,
            sidebar_pin,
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
        // Push the republished day timeline into its entity (live
        // re-match of preview/pin happens there). It returns the
        // active app; `sync_dashboard` applies the pie emphasis sync
        // after pushing the new slices (this screen is leased here,
        // so the timeline entity must not call back into it).
        let day_timeline = self.vm.as_ref().and_then(|vm| vm.day_timeline.clone());
        let active_app = self
            .timeline_view
            .update(cx, |view, cx| view.set_timeline(day_timeline, cx));
        self.sync_dashboard(active_app.as_deref(), cx);
        cx.notify();
    }

    /// Push the active app into the app-pie view: its slice
    /// emphasizes, others dim; an app folded into "Other" emphasizes
    /// nothing (see `resolve_pie_emphasis`). Called from the timeline
    /// entity (interaction path, via its weak back-reference) and
    /// from `sync_dashboard` after fresh slices are pushed; the pie
    /// entity itself notifies only on an actual emphasis change.
    pub(crate) fn sync_pie_emphasis(
        &mut self,
        active_app: Option<&str>,
        cx: &mut Context<'_, Self>,
    ) {
        let emphasized = self
            .vm
            .as_ref()
            .map(|vm| crate::chart::resolve_pie_emphasis(&vm.pie_app, active_app));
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
    /// `active_app` is the timeline entity's post-refresh active app.
    fn sync_dashboard(&mut self, active_app: Option<&str>, cx: &mut Context<'_, Self>) {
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
        // refresh re-match in the timeline entity above).
        self.sync_pie_emphasis(active_app, cx);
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
                    timeline_view: self.timeline_view.clone(),
                },
                window,
                cx,
            )
            .into_any_element(),
            None => RenderOnce::render(LoadingState, window, cx).into_any_element(),
        }
    }
}
