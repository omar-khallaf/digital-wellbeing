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

pub struct DashboardScreen {
    vm: Option<Arc<DashboardViewModel>>,
    apps_list: Entity<ListState<DashAppsDelegate>>,
    titles_list: Entity<ListState<DashTitlesDelegate>>,
    domains_list: Entity<ListState<DashDomainsDelegate>>,
    pie_app_view: Entity<PieChartView>,
    pie_category_view: Entity<PieChartView>,
    pie_domain_view: Entity<PieChartView>,
    /// Stored receiver task: dropping the screen cancels it.
    _vm_task: Task<()>,
}

impl DashboardScreen {
    pub fn new(
        mut rx: watch::Receiver<Option<Arc<DashboardViewModel>>>,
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
        });
        let pie_category_view = cx.new(|_| PieChartView {
            id: "pie-by-category",
            slices: Vec::new(),
        });
        let pie_domain_view = cx.new(|_| PieChartView {
            id: "pie-by-domain",
            slices: Vec::new(),
        });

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
        self.sync_dashboard(cx);
        cx.notify();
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
    }
}

impl Render for DashboardScreen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        match &self.vm {
            Some(vm) => RenderOnce::render(
                DashboardView {
                    vm: vm.clone(),
                    apps_list: self.apps_list.clone(),
                    titles_list: self.titles_list.clone(),
                    domains_list: self.domains_list.clone(),
                    pie_app_view: self.pie_app_view.clone(),
                    pie_category_view: self.pie_category_view.clone(),
                    pie_domain_view: self.pie_domain_view.clone(),
                },
                window,
                cx,
            )
            .into_any_element(),
            None => RenderOnce::render(LoadingState, window, cx).into_any_element(),
        }
    }
}
