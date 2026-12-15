use gpui::prelude::*;
use gpui::*;
use gpui_component::Disableable;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::h_flex;

use wellbeing_core::{AppClass, DomainPattern};

use super::PolicyEditor;
use crate::policies::domain::{PolicyTarget, policy_input_from};

#[cfg(feature = "gui-gpui")]
pub(crate) struct SaveDeleteButtons {
    pub editor: WeakEntity<PolicyEditor>,
    pub policy_edit_id: Option<wellbeing_core::PolicyId>,
}

#[cfg(feature = "gui-gpui")]
impl RenderOnce for SaveDeleteButtons {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let editor = self.editor;
        let policy_edit_id = self.policy_edit_id;
        h_flex()
            .gap_2()
            .child(
                Button::new("save-policy")
                    .label("Save")
                    .primary()
                    .on_click({
                        let editor = editor.clone();
                        move |_, _window, app| {
                            if let Some(editor) = editor.upgrade() {
                                editor.update(app, |this, cx| {
                                    this.save_policy(cx);
                                });
                            }
                        }
                    }),
            )
            .child(
                Button::new("delete-policy")
                    .label("Delete")
                    .danger()
                    .when(policy_edit_id.is_none(), |b| b.disabled(true))
                    .on_click({
                        let editor = editor.clone();
                        move |_, _window, app| {
                            if let Some(editor) = editor.upgrade() {
                                editor.update(app, |this, cx| {
                                    this.delete_policy(cx);
                                });
                            }
                        }
                    }),
            )
            .into_any_element()
    }
}

impl PolicyEditor {
    /// Save click: fold the input values into the form and persist.
    /// Domain patterns are validated at save: an invalid pattern
    /// aborts before any spawn and surfaces in the editor (no silent
    /// fallback). On success the editor closes; the flow's
    /// `PolicyChanged` publish carries the refreshed VM here.
    pub(crate) fn save_policy(&mut self, cx: &mut Context<'_, Self>) {
        if self.policy_in_flight || self.policy_edit.is_none() {
            return;
        }
        let tl = self
            .time_limit_input
            .read(cx)
            .value()
            .parse::<i64>()
            .unwrap_or(0);
        let ai = self.app_class_input.read(cx).value().to_string();
        let di = self.domain_input.read(cx).value().to_string();
        let pr = self
            .priority_input
            .read(cx)
            .value()
            .parse::<i64>()
            .unwrap_or(100);

        if matches!(
            self.policy_edit.as_ref().map(|(t, _)| t),
            Some(PolicyTarget::Domain(_))
        ) {
            match DomainPattern::new(&di) {
                Ok(pattern) => {
                    if let Some((target, form)) = self.policy_edit.as_mut() {
                        *target = PolicyTarget::Domain(pattern.clone());
                        form.domain = pattern;
                    }
                    self.validation_errors.clear();
                }
                Err(e) => {
                    let reason = e.to_string();
                    let reason = reason.strip_prefix("invalid argument: ").unwrap_or(&reason);
                    let message = format!("Invalid domain pattern \"{di}\": {reason}");
                    self.validation_errors = vec![message];
                    cx.notify();
                    return;
                }
            }
        }
        if let Some((_, ref mut form)) = self.policy_edit {
            form.time_limit_minutes = tl;
            form.app_class = AppClass::new(&ai).unwrap_or_else(|_| form.app_class.clone());
            form.priority = pr;
            form.schedule_json =
                serde_json::to_string(&form.schedules).unwrap_or_else(|_| "[]".into());
        }
        if let Some((target, form)) = self.policy_edit.clone() {
            let input = policy_input_from(target, &form);
            let edit_id = self.policy_edit_id;
            let repo = self.policies_repo.clone();
            let screen = self.screen.clone();
            self.policy_in_flight = true;
            let task = cx.spawn(async move |this, cx| {
                let res = match edit_id {
                    Some(id) => repo.update_policy(id, input).await,
                    None => repo.create_policy(input).await.map(|_| ()),
                };
                if res.is_ok() {
                    let _ = this.update(cx, |this, cx| {
                        this.policy_edit = None;
                        this.policy_edit_id = None;
                        this.policy_in_flight = false;
                        cx.notify();
                    });
                    // Clear the list selection through the screen
                    // (list entity only; the screen does not notify).
                    if let Some(screen) = screen.upgrade() {
                        screen.update(cx, |this, cx| {
                            this.sync_policy_selection(cx);
                        });
                    }
                } else {
                    let _ = this.update(cx, |this, _cx| {
                        this.policy_in_flight = false;
                    });
                }
            });
            self.policy_task = Some(task);
        }
    }

    /// Delete click: remove the open policy, then close the editor;
    /// the flow's `PolicyChanged` publish carries the refreshed VM.
    pub(crate) fn delete_policy(&mut self, cx: &mut Context<'_, Self>) {
        if self.policy_in_flight {
            return;
        }
        let Some(id) = self.policy_edit_id else {
            return;
        };
        let repo = self.policies_repo.clone();
        let screen = self.screen.clone();
        self.policy_in_flight = true;
        let task = cx.spawn(async move |this, cx| {
            let _ = repo.delete_policy(id).await;
            let _ = this.update(cx, |this, cx| {
                this.policy_edit = None;
                this.policy_edit_id = None;
                this.policy_in_flight = false;
                cx.notify();
            });
            // Clear the list selection through the screen (list
            // entity only; the screen does not notify).
            if let Some(screen) = screen.upgrade() {
                screen.update(cx, |this, cx| {
                    this.sync_policy_selection(cx);
                });
            }
        });
        self.policy_task = Some(task);
    }
}
