//! `PoliciesScreen` entity — owns everything policies: the latest
//! [`PoliciesViewModel`], the policies list entity, the editor form
//! state, all eight editor/schedule input entities (with their
//! subscriptions stored here), the policy repository handle, the
//! refresh sender, the in-flight save/delete task, and the
//! watch-receiver task that feeds them.
//!
//! Created once at window setup; VM publishes update this entity only
//! (`apply_vm` + its own `cx.notify()`), so policies traffic never
//! repaints the shell or sibling screens. The editor form survives VM
//! publishes untouched (`sync_policies` only pushes the list delegate);
//! input values re-sync only on explicit selection/new-policy intent.
//! Save/delete completions merely close the editor — the policies flow
//! republishes through the watch channel via the daemon's
//! `PolicyChanged` signal, which the receiver applies here.
//!
//! [`PoliciesViewModel`]: crate::policies::PoliciesViewModel

use std::sync::Arc;

use gpui::prelude::*;
use gpui::*;
use gpui_component::input::{InputEvent, InputState, NumberInputEvent, StepAction};
use gpui_component::list::ListState;
use tokio::sync::{broadcast, watch};
use wellbeing_core::{AppClass, DomainPattern, PolicyId};

use crate::components::{LoadingState, PolListDelegate};
use crate::vm_change::arc_payload_changed;

use super::super::data::PoliciesRepo;
use super::super::domain::{PoliciesViewModel, PolicyConfigForm, PolicyTarget};
use super::PoliciesView;

pub struct PoliciesScreen {
    /// Shared sidebar-pin flag (owned by `AppState`); layout tier is
    /// derived fresh from it and the viewport width on every render.
    sidebar_pin: Arc<std::sync::atomic::AtomicU8>,
    vm: Option<Arc<PoliciesViewModel>>,
    pol_list: Entity<ListState<PolListDelegate>>,
    /// Live editing state for the policy editor (target + form).
    pub(crate) policy_edit: Option<(PolicyTarget, PolicyConfigForm)>,
    /// Policy id currently being edited (None = creating new).
    pub(crate) policy_edit_id: Option<PolicyId>,
    pub(crate) time_limit_input: Entity<InputState>,
    pub(crate) app_class_input: Entity<InputState>,
    pub(crate) domain_input: Entity<InputState>,
    pub(crate) priority_input: Entity<InputState>,
    pub(crate) schedule_start_hour: Entity<InputState>,
    pub(crate) schedule_start_minute: Entity<InputState>,
    pub(crate) schedule_end_hour: Entity<InputState>,
    pub(crate) schedule_end_minute: Entity<InputState>,
    _time_limit_sub: Subscription,
    _app_class_sub: Subscription,
    _domain_sub: Subscription,
    _priority_sub: Subscription,
    /// Held gpui Task for in-flight policy save/delete operations.
    /// Kept alive until the D-Bus call completes — dropping it would cancel.
    pub(crate) policy_task: Option<Task<()>>,
    /// True while a save/delete spawn is outstanding; clicks are
    /// ignored until its completion clears the flag.
    pub(crate) policy_in_flight: bool,
    /// Repository for policy CRUD operations.
    pub(crate) policies_repo: PoliciesRepo,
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
        // The list delegate reaches this screen through a weak handle
        // (row clicks upgrade it in the handler, never in render).
        // Captured from this entity's context before the list entity
        // exists; the reserved slot makes the handle valid as soon as
        // construction finishes.
        let screen = cx.weak_entity();
        let pol_list = cx.new(|cx| {
            ListState::new(
                PolListDelegate {
                    screen,
                    policies: Arc::new(Vec::new()),
                    selected_id: None,
                },
                window,
                cx,
            )
        });

        // Editor inputs are created once here and reused for every
        // edit session; `sync_editor_inputs` pushes the form values
        // on selection/new-policy. Schedule inputs are never synced
        // (their values are read only when adding a window).
        let default_form = PolicyConfigForm::default();
        let time_limit_desired = default_form.time_limit_minutes.to_string();
        let time_limit_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).submit_on_enter(true);
            s.set_value(time_limit_desired, window, cx);
            s
        });
        let _time_limit_sub = cx.subscribe_in(
            &time_limit_input,
            window,
            |this: &mut PoliciesScreen,
             state: &Entity<InputState>,
             event: &NumberInputEvent,
             window: &mut Window,
             cx: &mut Context<'_, PoliciesScreen>| {
                this.on_time_limit_step(event, state, window, cx);
            },
        );

        let app_class_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. firefox, kitty, Code"));
        let _app_class_sub = cx.subscribe(
            &app_class_input,
            |this: &mut PoliciesScreen, state: Entity<InputState>, event: &InputEvent, cx| {
                this.on_app_class_change(state, event, cx);
            },
        );

        let domain_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. youtube.com, *.example.com"));
        let _domain_sub = cx.subscribe(
            &domain_input,
            |this: &mut PoliciesScreen, state: Entity<InputState>, event: &InputEvent, cx| {
                this.on_domain_change(state, event, cx);
            },
        );

        let priority_desired = default_form.priority.to_string();
        let priority_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).submit_on_enter(true);
            s.set_value(priority_desired, window, cx);
            s
        });
        let _priority_sub = cx.subscribe_in(
            &priority_input,
            window,
            |this: &mut PoliciesScreen,
             state: &Entity<InputState>,
             event: &NumberInputEvent,
             window: &mut Window,
             cx: &mut Context<'_, PoliciesScreen>| {
                this.on_priority_step(event, state, window, cx);
            },
        );

        let schedule_start_hour = cx.new(|cx| InputState::new(window, cx).placeholder("0-23"));
        let schedule_start_minute = cx.new(|cx| InputState::new(window, cx).placeholder("0-59"));
        let schedule_end_hour = cx.new(|cx| InputState::new(window, cx).placeholder("0-23"));
        let schedule_end_minute = cx.new(|cx| InputState::new(window, cx).placeholder("0-59"));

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
            policy_edit: None,
            policy_edit_id: None,
            time_limit_input,
            app_class_input,
            domain_input,
            priority_input,
            schedule_start_hour,
            schedule_start_minute,
            schedule_end_hour,
            schedule_end_minute,
            _time_limit_sub,
            _app_class_sub,
            _domain_sub,
            _priority_sub,
            policy_task: None,
            policy_in_flight: false,
            policies_repo,
            pol_refresh_tx,
            _vm_task,
        }
    }

    /// Nudge the policies flow to refetch (tab activation catch-up from
    /// the shell; flows defer fetches while this screen is hidden).
    pub(crate) fn request_refresh(&self) {
        let _ = self.pol_refresh_tx.send(());
    }

    /// Mutable access to the VM with copy-on-write: the VM is shared
    /// as `Arc` for cheap per-render threading, so editor mutations
    /// (validation errors) clone-on-write only when another `Arc`
    /// reference is still live.
    pub(crate) fn policies_vm_mut(&mut self) -> Option<&mut PoliciesViewModel> {
        self.vm.as_mut().map(Arc::make_mut)
    }

    /// List-row click: clear validation, then toggle — re-clicking the
    /// open policy closes the editor; any other row opens it with the
    /// row's form values pushed into the inputs.
    pub(crate) fn toggle_policy_selection(
        &mut self,
        pid: PolicyId,
        target: PolicyTarget,
        form: PolicyConfigForm,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(vm) = self.policies_vm_mut() {
            vm.validation_errors.clear();
        }
        if self.policy_edit_id == Some(pid) {
            self.policy_edit_id = None;
            self.policy_edit = None;
            cx.notify();
            return;
        }
        self.policy_edit_id = Some(pid);
        self.policy_edit = Some((target, form));
        self.sync_editor_inputs(window, cx);
        cx.notify();
    }

    /// "New Policy" click: open a fresh editor on the default form.
    pub(crate) fn new_policy(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.policy_edit_id = None;
        self.policy_edit = Some((PolicyTarget::Any, PolicyConfigForm::default()));
        if let Some(vm) = self.policies_vm_mut() {
            vm.validation_errors.clear();
        }
        self.sync_editor_inputs(window, cx);
        cx.notify();
    }

    /// Push the open form's values into the editor inputs. Runs only
    /// on selection/new-policy intent (event handlers) — never on VM
    /// publish, so in-progress edits survive background refreshes.
    /// The domain input syncs only for Domain targets.
    fn sync_editor_inputs(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some((target, form)) = &self.policy_edit else {
            return;
        };
        let time_limit = form.time_limit_minutes.to_string();
        let app_class = form.app_class.to_string();
        let domain = if matches!(target, PolicyTarget::Domain(_)) {
            Some(form.domain.to_string())
        } else {
            None
        };
        let priority = form.priority.to_string();

        self.time_limit_input.update(cx, |state, cx| {
            if state.value() != time_limit.as_str() {
                state.set_value(time_limit, window, cx);
            }
        });
        self.app_class_input.update(cx, |state, cx| {
            if state.value() != app_class.as_str() {
                state.set_value(app_class, window, cx);
            }
        });
        match domain {
            Some(domain) => {
                self.domain_input.update(cx, |state, cx| {
                    if state.value() != domain.as_str() {
                        state.set_value(domain, window, cx);
                    }
                });
            }
            None => {
                if !self.domain_input.read(cx).value().is_empty() {
                    self.domain_input.update(cx, |state, cx| {
                        state.set_value(String::new(), window, cx);
                    });
                }
            }
        }
        self.priority_input.update(cx, |state, cx| {
            if state.value() != priority.as_str() {
                state.set_value(priority, window, cx);
            }
        });
    }

    fn on_time_limit_step(
        &mut self,
        event: &NumberInputEvent,
        state: &Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match event {
            NumberInputEvent::Step(StepAction::Increment) => {
                let cur = state.read(cx).value().parse::<i64>().unwrap_or(0);
                let new_val = cur + 1;
                state.update(cx, |input, cx| {
                    input.set_value(new_val.to_string(), window, cx);
                });
                if let Some((_, ref mut form)) = self.policy_edit {
                    form.time_limit_minutes = new_val;
                }
            }
            NumberInputEvent::Step(StepAction::Decrement) => {
                let cur = state.read(cx).value().parse::<i64>().unwrap_or(0);
                let new_val = (cur - 1).max(0);
                state.update(cx, |input, cx| {
                    input.set_value(new_val.to_string(), window, cx);
                });
                if let Some((_, ref mut form)) = self.policy_edit {
                    form.time_limit_minutes = new_val;
                }
            }
        }
    }

    fn on_priority_step(
        &mut self,
        event: &NumberInputEvent,
        state: &Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        match event {
            NumberInputEvent::Step(StepAction::Increment) => {
                let cur = state.read(cx).value().parse::<i64>().unwrap_or(100);
                let new_val = cur + 1;
                state.update(cx, |input, cx| {
                    input.set_value(new_val.to_string(), window, cx);
                });
                if let Some((_, ref mut form)) = self.policy_edit {
                    form.priority = new_val;
                }
            }
            NumberInputEvent::Step(StepAction::Decrement) => {
                let cur = state.read(cx).value().parse::<i64>().unwrap_or(100);
                let new_val = (cur - 1).max(1);
                state.update(cx, |input, cx| {
                    input.set_value(new_val.to_string(), window, cx);
                });
                if let Some((_, ref mut form)) = self.policy_edit {
                    form.priority = new_val;
                }
            }
        }
    }

    fn on_app_class_change(
        &mut self,
        state: Entity<InputState>,
        event: &InputEvent,
        cx: &mut Context<'_, Self>,
    ) {
        if let InputEvent::Change = event {
            let val = state.read(cx).value().to_string();
            if let Some((_, ref mut form)) = self.policy_edit {
                form.app_class = AppClass::new(&val).unwrap_or_else(|_| form.app_class.clone());
            }
        }
    }

    fn on_domain_change(
        &mut self,
        state: Entity<InputState>,
        event: &InputEvent,
        cx: &mut Context<'_, Self>,
    ) {
        if let InputEvent::Change = event {
            let val = state.read(cx).value().to_string();
            if let Ok(pattern) = DomainPattern::new(&val)
                && let Some((_, ref mut form)) = self.policy_edit
            {
                form.domain = pattern;
            }
        }
    }

    /// Replace the current VM (pointer-identity gated) and push it into
    /// the list entity. Runs inside `entity.update` from the receiver
    /// task — never from render.
    fn apply_vm(&mut self, vm: Option<Arc<PoliciesViewModel>>, cx: &mut Context<'_, Self>) {
        if !arc_payload_changed(&self.vm, &vm) {
            return;
        }
        self.vm = vm;
        self.sync_policies(cx);
        cx.notify();
    }

    /// Push the policies list into its delegate. Called from
    /// `apply_vm` only, when the payload Arc changed. The editor
    /// form and inputs are deliberately untouched here.
    fn sync_policies(&mut self, cx: &mut Context<'_, Self>) {
        let Some(ref vm) = self.vm else {
            return;
        };
        let policies = Arc::new(vm.policies.clone());
        let selected_id = self.policy_edit_id;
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
            Some(vm) => {
                let editor = self.render_editor(window, cx, vm, tier);
                RenderOnce::render(
                    PoliciesView {
                        tier,
                        vm: vm.clone(),
                        pol_list: self.pol_list.clone(),
                        editor,
                        screen: cx.weak_entity(),
                    },
                    window,
                    cx,
                )
                .into_any_element()
            }
            None => RenderOnce::render(LoadingState, window, cx).into_any_element(),
        }
    }
}
