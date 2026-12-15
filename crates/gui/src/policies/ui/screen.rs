//! `PoliciesScreen` entity — owns the latest [`PoliciesViewModel`],
//! the policies list entity, the policy editor entity
//! ([`PolicyEditor`]), the refresh sender, and the watch-receiver
//! task that feeds them.
//!
//! Created once at window setup; VM publishes update this entity only
//! (`apply_vm` + its own `cx.notify()`), so policies traffic never
//! repaints the shell or sibling screens. Editor interactions notify
//! only the editor entity; the list delegate's `selected_id` is synced
//! separately and notifies only the list entity. The editor form
//! survives VM publishes untouched (`sync_policies` only pushes the
//! list delegate; input values re-sync only on explicit
//! selection/new-policy intent, inside the editor). Save/delete
//! completions close the editor (inside its own task) and clear the
//! list selection through this entity's `sync_policy_selection` — the
//! policies flow republishes through the watch channel via the
//! daemon's `PolicyChanged` signal, which the receiver applies here.
//!
//! [`PoliciesViewModel`]: crate::policies::PoliciesViewModel
//! [`PolicyEditor`]: super::editor::PolicyEditor

use std::sync::Arc;

use gpui::prelude::*;
use gpui::*;
use gpui_component::list::ListState;
use tokio::sync::{broadcast, watch};
use wellbeing_core::PolicyId;

use crate::components::{LoadingState, PolListDelegate};
use crate::vm_change::arc_payload_changed;

use super::super::data::PoliciesRepo;
use super::super::domain::{PoliciesViewModel, PolicyConfigForm, PolicyTarget};
use super::PoliciesView;
use super::editor::PolicyEditor;

pub struct PoliciesScreen {
    /// Shared sidebar-pin flag (owned by `AppState`); layout tier is
    /// derived fresh from it and the viewport width on every render.
    sidebar_pin: Arc<std::sync::atomic::AtomicU8>,
    vm: Option<Arc<PoliciesViewModel>>,
    pol_list: Entity<ListState<PolListDelegate>>,
    /// Editor entity: owns all form/input state and its subscriptions.
    /// Strong-owned by this screen; parent never updates it in render.
    editor: Entity<PolicyEditor>,
    /// Manual-refresh trigger for the policies flow task; retained so
    /// tab activation can nudge a catch-up fetch.
    pol_refresh_tx: broadcast::Sender<()>,
    /// Stored receiver task: dropping the screen cancels it.
    _vm_task: Task<()>,
}

impl PoliciesScreen {
    pub fn new(
        mut rx: watch::Receiver<Option<Arc<PoliciesViewModel>>>,
        policies_repo: PoliciesRepo,
        pol_refresh_tx: broadcast::Sender<()>,
        sidebar_pin: Arc<std::sync::atomic::AtomicU8>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        // The list delegate and the editor reach this screen through a
        // weak handle (row clicks / save-delete completion upgrade it
        // in handlers, never in render). Captured from this entity's
        // context before those entities exist; the reserved slot makes
        // the handle valid as soon as construction finishes.
        let screen = cx.weak_entity();
        let pol_list = cx.new(|cx| {
            ListState::new(
                PolListDelegate {
                    screen: screen.clone(),
                    policies: Arc::new(Vec::new()),
                    selected_id: None,
                },
                window,
                cx,
            )
        });

        let editor = cx.new(|cx| {
            PolicyEditor::new(
                policies_repo.clone(),
                sidebar_pin.clone(),
                screen.clone(),
                window,
                cx,
            )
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
            sidebar_pin,
            vm: None,
            pol_list,
            editor,
            pol_refresh_tx,
            _vm_task,
        }
    }

    /// Nudge the policies flow to refetch (tab activation catch-up from
    /// the shell; flows defer fetches while this screen is hidden).
    pub(crate) fn request_refresh(&self) {
        let _ = self.pol_refresh_tx.send(());
    }

    /// List-row click (called from the list delegate via this screen's
    /// weak handle): delegate open/close to the editor entity, then
    /// sync the list delegate's `selected_id` (notifying only the list
    /// entity on change). This screen does not notify.
    pub(crate) fn toggle_policy_selection(
        &mut self,
        pid: PolicyId,
        target: PolicyTarget,
        form: PolicyConfigForm,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.toggle_policy_selection(pid, target, form, window, cx);
        });
        self.sync_policy_selection(cx);
    }

    /// "New Policy" click (called from `PolicyHeader` via this
    /// screen's weak handle): delegate to the editor entity, then
    /// sync the list selection (cleared). This screen does not notify.
    pub(crate) fn new_policy(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.editor.update(cx, |editor, cx| {
            editor.new_policy(window, cx);
        });
        self.sync_policy_selection(cx);
    }

    /// Push the editor's current selection into the list delegate,
    /// notifying only the list entity when it actually changes.
    /// Called from open/close/new above and from the editor's
    /// save/delete completion (via this screen's weak handle).
    pub(crate) fn sync_policy_selection(&mut self, cx: &mut Context<'_, Self>) {
        let selected_id = self.editor.read(cx).policy_edit_id;
        self.pol_list.update(cx, |state, cx| {
            if state.delegate_mut().selected_id != selected_id {
                state.delegate_mut().selected_id = selected_id;
                cx.notify();
            }
        });
    }

    /// Replace the current VM (pointer-identity gated) and push it into
    /// the list entity and the editor's categories. Runs inside
    /// `entity.update` from the receiver task — never from render.
    /// The `cx.notify()` here is the screen's own: header count, the
    /// list card, and the categories section are VM-driven.
    fn apply_vm(&mut self, vm: Option<Arc<PoliciesViewModel>>, cx: &mut Context<'_, Self>) {
        if !arc_payload_changed(&self.vm, &vm) {
            return;
        }
        let categories = vm.as_ref().map(|vm| vm.categories.clone());
        self.vm = vm;
        self.sync_policies(cx);
        if let Some(categories) = categories {
            self.editor.update(cx, |editor, cx| {
                editor.set_categories(categories, cx);
            });
        }
        cx.notify();
    }

    /// Push the policies list into its delegate. Called from
    /// `apply_vm` only, when the payload Arc changed. The editor
    /// form and inputs are deliberately untouched here (the delegate
    /// `selected_id` mirrors the editor's open policy).
    fn sync_policies(&mut self, cx: &mut Context<'_, Self>) {
        let Some(ref vm) = self.vm else {
            return;
        };
        let policies = Arc::new(vm.policies.clone());
        let selected_id = self.editor.read(cx).policy_edit_id;
        self.pol_list.update(cx, |state, _| {
            state.delegate_mut().policies = policies;
            state.delegate_mut().selected_id = selected_id;
        });
    }
}

impl Render for PoliciesScreen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let tier = crate::appshell::LayoutTier::resolve(
            window.viewport_size().width.as_f32(),
            crate::appshell::SidebarPin::load(&self.sidebar_pin),
        )
        .1;
        match &self.vm {
            Some(vm) => RenderOnce::render(
                PoliciesView {
                    tier,
                    vm: vm.clone(),
                    pol_list: self.pol_list.clone(),
                    editor: self.editor.clone(),
                    screen: cx.weak_entity(),
                },
                window,
                cx,
            )
            .into_any_element(),
            None => RenderOnce::render(LoadingState, window, cx).into_any_element(),
        }
    }
}
