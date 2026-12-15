//! `PolicyEditor` entity — owns all policy-editor state: the open
//! form (`policy_edit`/`policy_edit_id`), all eight input entities
//! and their subscriptions, the in-flight save/delete task, the
//! repository handle, validation errors, the latest categories, and
//! the shared sidebar-pin flag (layout tier is derived fresh from it
//! and the viewport width on every render, like `DailyBarChartView`).
//!
//! Editor interactions (open/close, target/kind/category/schedule
//! edits, save/delete validation) notify only this entity. Input
//! typing/steppers stay input-local (no notify here). The screen
//! reaches this entity only from handlers (`toggle_policy_selection`,
//! `new_policy`, `apply_vm` category push) and through the stored
//! weak screen handle on save/delete completion (list-selection sync).

use std::sync::Arc;

use gpui::prelude::*;
use gpui::*;
use gpui_component::input::{InputEvent, InputState, NumberInputEvent, StepAction};
use gpui_component::v_flex;
use wellbeing_core::{AppClass, Category, DomainPattern, PolicyId};

use crate::components::Card;
use crate::policies::PoliciesScreen;
use crate::theme;

use crate::policies::data::PoliciesRepo;
use crate::policies::domain::{PolicyConfigForm, PolicyTarget};
use crate::policies::ui::EmptyHint;

#[cfg(feature = "gui-gpui")]
mod actions;
#[cfg(feature = "gui-gpui")]
mod form_body;
#[cfg(feature = "gui-gpui")]
mod schedule;

#[cfg(feature = "gui-gpui")]
use actions::SaveDeleteButtons;
#[cfg(feature = "gui-gpui")]
use form_body::FormBody;
#[cfg(feature = "gui-gpui")]
use schedule::ScheduleSection;

pub struct PolicyEditor {
    /// Shared sidebar-pin flag (owned by `AppState`, shared with the
    /// screen); tier is derived from it on every render.
    sidebar_pin: Arc<std::sync::atomic::AtomicU8>,
    /// Back-reference to the owning screen, used only on save/delete
    /// completion to clear the list selection. Weak: the screen
    /// strong-owns this editor.
    pub(crate) screen: WeakEntity<PoliciesScreen>,
    /// Live editing state for the policy editor (target + form).
    pub(crate) policy_edit: Option<(PolicyTarget, PolicyConfigForm)>,
    /// Policy id currently being edited (None = creating new, or
    /// closed when `policy_edit` is also None).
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
    /// Per-field validation error messages shown in the editor form.
    pub(crate) validation_errors: Vec<String>,
    /// Latest categories from the VM (pushed by the screen on publish;
    /// notifies this entity only when the Arc actually changes).
    pub(crate) categories: Arc<[Category]>,
}

impl PolicyEditor {
    pub fn new(
        policies_repo: PoliciesRepo,
        sidebar_pin: Arc<std::sync::atomic::AtomicU8>,
        screen: WeakEntity<PoliciesScreen>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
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
            |this: &mut PolicyEditor,
             state: &Entity<InputState>,
             event: &NumberInputEvent,
             window: &mut Window,
             cx: &mut Context<'_, PolicyEditor>| {
                this.on_time_limit_step(event, state, window, cx);
            },
        );

        let app_class_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. firefox, kitty, Code"));
        let _app_class_sub = cx.subscribe(
            &app_class_input,
            |this: &mut PolicyEditor, state: Entity<InputState>, event: &InputEvent, cx| {
                this.on_app_class_change(state, event, cx);
            },
        );

        let domain_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("e.g. youtube.com, *.example.com"));
        let _domain_sub = cx.subscribe(
            &domain_input,
            |this: &mut PolicyEditor, state: Entity<InputState>, event: &InputEvent, cx| {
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
            |this: &mut PolicyEditor,
             state: &Entity<InputState>,
             event: &NumberInputEvent,
             window: &mut Window,
             cx: &mut Context<'_, PolicyEditor>| {
                this.on_priority_step(event, state, window, cx);
            },
        );

        let schedule_start_hour = cx.new(|cx| InputState::new(window, cx).placeholder("0-23"));
        let schedule_start_minute = cx.new(|cx| InputState::new(window, cx).placeholder("0-59"));
        let schedule_end_hour = cx.new(|cx| InputState::new(window, cx).placeholder("0-23"));
        let schedule_end_minute = cx.new(|cx| InputState::new(window, cx).placeholder("0-59"));

        Self {
            sidebar_pin,
            screen,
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
            validation_errors: Vec::new(),
            categories: Arc::default(),
        }
    }

    /// Replace the category list (called from the screen's `apply_vm`
    /// on VM publishes); notifies this entity only when the Arc
    /// pointer actually changes.
    pub(crate) fn set_categories(
        &mut self,
        categories: Arc<[Category]>,
        cx: &mut Context<'_, Self>,
    ) {
        if !Arc::ptr_eq(&self.categories, &categories) {
            self.categories = categories;
            cx.notify();
        }
    }

    /// List-row click: clear validation, then toggle — re-clicking the
    /// open policy closes the editor; any other row opens it with the
    /// row's form values pushed into the inputs. Notifies only this
    /// entity; the screen syncs the list selection after the call.
    pub(crate) fn toggle_policy_selection(
        &mut self,
        pid: PolicyId,
        target: PolicyTarget,
        form: PolicyConfigForm,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.validation_errors.clear();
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
        self.validation_errors.clear();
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
}

#[cfg(feature = "gui-gpui")]
impl Render for PolicyEditor {
    /// The editor form (create/edit). Uses gpui_component Button controls;
    /// Save/Delete persist through the daemon client. Leaves receive a
    /// weak handle to this entity and upgrade it only in handlers.
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let tier = crate::appshell::LayoutTier::resolve(
            window.viewport_size().width.as_f32(),
            crate::appshell::SidebarPin::load(&self.sidebar_pin),
        )
        .1;
        let editor = cx.weak_entity();
        let (target, target_label, form) = match &self.policy_edit {
            Some((t, f)) => {
                let label = match t {
                    PolicyTarget::App(id) => {
                        format!("Editing app: {}", id)
                    }
                    PolicyTarget::Category(name) => {
                        format!("Editing category: {}", name)
                    }
                    PolicyTarget::Domain(d) => {
                        format!("Editing domain: {}", d)
                    }
                    PolicyTarget::Any => "Editing: All targets".to_string(),
                };
                (t, label, f)
            }
            None => {
                return RenderOnce::render(
                    Card {
                        title: Some("Policy Editor".into()),
                        children: vec![
                            RenderOnce::render(
                                EmptyHint {
                                    message: "Select a policy to edit, or create a new one.".into(),
                                },
                                window,
                                cx,
                            )
                            .into_any_element(),
                        ],
                    },
                    window,
                    cx,
                )
                .into_any_element();
            }
        };

        let show_time_limit = form.kind == "TimeLimit" || form.kind == "Notify";
        let is_app_target = matches!(target, PolicyTarget::App(_));
        let is_cat_target = matches!(target, PolicyTarget::Category(_));
        let is_domain_target = matches!(target, PolicyTarget::Domain(_));

        let editor_form = v_flex()
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::text_primary(&*cx))
                    .child(target_label),
            )
            .child(RenderOnce::render(
                FormBody {
                    tier,
                    editor: editor.clone(),
                    form: form.clone(),
                    categories: self.categories.clone(),
                    target: target.clone(),
                    is_app_target,
                    is_cat_target,
                    is_domain_target,
                    show_time_limit,
                    app_class_input: self.app_class_input.clone(),
                    domain_input: self.domain_input.clone(),
                    time_limit_input: self.time_limit_input.clone(),
                    priority_input: self.priority_input.clone(),
                },
                window,
                cx,
            ))
            .when(!self.validation_errors.is_empty(), |el| {
                el.child(gpui_component::v_flex().gap_1().children(
                    self.validation_errors.iter().map(|e| {
                        div()
                            .text_xs()
                            .text_color(theme::danger(&*cx))
                            .child(e.clone())
                            .into_any_element()
                    }),
                ))
            })
            .child(RenderOnce::render(
                ScheduleSection {
                    tier,
                    editor: editor.clone(),
                    form: form.clone(),
                    schedule_start_hour: self.schedule_start_hour.clone(),
                    schedule_start_minute: self.schedule_start_minute.clone(),
                    schedule_end_hour: self.schedule_end_hour.clone(),
                    schedule_end_minute: self.schedule_end_minute.clone(),
                },
                window,
                cx,
            ))
            .child(RenderOnce::render(
                SaveDeleteButtons {
                    editor,
                    policy_edit_id: self.policy_edit_id,
                },
                window,
                cx,
            ));

        RenderOnce::render(
            Card {
                title: Some("Policy Editor".into()),
                children: vec![editor_form.into_any_element()],
            },
            window,
            cx,
        )
        .into_any_element()
    }
}
