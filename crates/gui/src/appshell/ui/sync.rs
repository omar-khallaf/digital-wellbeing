use std::sync::Arc;

use gpui::prelude::*;

use crate::components::{AppEntryView, DomainEntryView, TitleEntryView};

use crate::appshell::data::App;

impl App {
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
