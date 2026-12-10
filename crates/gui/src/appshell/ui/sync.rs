use std::sync::Arc;

use gpui::prelude::*;

use crate::appshell::data::App;

impl App {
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
