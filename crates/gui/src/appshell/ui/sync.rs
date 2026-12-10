use std::sync::Arc;

use gpui::prelude::*;

use crate::components::{AppBadge, AppEntryView, DomainEntryView, TitleEntryView};
use crate::theme::*;

use crate::appshell::data::App;

impl App {
    /// Push dashboard VM lists/pies into their delegates/chart entities.
    /// Called only from the dashboard receiver when its `Arc` changed.
    pub fn sync_dashboard(&mut self, cx: &mut Context<'_, Self>) {
        let Some(ref vm) = self.dashboard_vm else {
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
        if let Some(list) = &self.dash_apps_list {
            list.update(cx, |state, _| {
                state.delegate_mut().items = entries;
            });
        }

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
        if let Some(list) = &self.dash_titles_list {
            list.update(cx, |state, _| {
                state.delegate_mut().items = entries;
            });
        }

        // Push pie data into the chart entities; each notifies only
        // its own subtree (kit hover repaints then stay chart-local).
        if let Some(view) = &self.pie_app_view {
            let slices = vm.pie_app.clone();
            view.update(cx, |state, cx| {
                state.slices = slices;
                cx.notify();
            });
        }
        if let Some(view) = &self.pie_category_view {
            let slices = vm.pie_category.clone();
            view.update(cx, |state, cx| {
                state.slices = slices;
                cx.notify();
            });
        }
    }

    /// Push reports VM lists/bar data into their delegates/chart entity.
    /// Called only from the reports receiver when its `Arc` changed.
    pub fn sync_reports(&mut self, cx: &mut Context<'_, Self>) {
        let Some(ref vm) = self.reports_vm else {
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
        if let Some(list) = &self.rep_apps_list {
            list.update(cx, |state, _| {
                state.delegate_mut().items = entries;
            });
        }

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
        if let Some(list) = &self.rep_domains_list {
            list.update(cx, |state, _| {
                state.delegate_mut().items = entries;
            });
        }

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
        if let Some(list) = &self.rep_titles_list {
            list.update(cx, |state, _| {
                state.delegate_mut().items = entries;
            });
        }

        if let Some(view) = &self.daily_bar_view {
            let data = vm.bar_chart.clone();
            view.update(cx, |state, cx| {
                state.data = data;
                cx.notify();
            });
        }
    }

    /// Push the policies list into its delegate. Called only from the
    /// policies receiver when its `Arc` changed.
    pub fn sync_policies(&mut self, cx: &mut Context<'_, Self>) {
        let Some(ref vm) = self.policies_vm else {
            return;
        };
        let policies = Arc::new(vm.policies.clone());
        let selected_id = self.policy_edit_id;
        if let Some(list) = &self.pol_list {
            list.update(cx, |state, _| {
                state.delegate_mut().policies = policies;
                state.delegate_mut().selected_id = selected_id;
            });
        }
    }
}
