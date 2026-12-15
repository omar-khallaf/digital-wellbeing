use std::sync::Arc;

use gpui::prelude::*;
use gpui::*;
use gpui_component::v_flex;

use crate::components::Card;
use crate::policies::PoliciesScreen;
use crate::theme;

use crate::policies::domain::{PoliciesViewModel, PolicyTarget};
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

#[cfg(feature = "gui-gpui")]
impl PoliciesScreen {
    /// The editor form (create/edit). Uses gpui_component Button controls;
    /// Save/Delete persist through the daemon client. Called directly
    /// from this entity's own `Render` (same entity — no slot needed);
    /// leaves receive a weak handle and upgrade it only in handlers.
    pub fn render_editor(
        &self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
        vm: &Arc<PoliciesViewModel>,
        tier: crate::appshell::LayoutTier,
    ) -> AnyElement {
        let screen = cx.weak_entity();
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

        let editor = v_flex()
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
                    screen: screen.clone(),
                    form: form.clone(),
                    vm: vm.clone(),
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
            .when(!vm.validation_errors.is_empty(), |el| {
                el.child(gpui_component::v_flex().gap_1().children(
                    vm.validation_errors.iter().map(|e| {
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
                    screen: screen.clone(),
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
                    screen,
                    policy_edit_id: self.policy_edit_id,
                },
                window,
                cx,
            ));

        RenderOnce::render(
            Card {
                title: Some("Policy Editor".into()),
                children: vec![editor.into_any_element()],
            },
            window,
            cx,
        )
        .into_any_element()
    }
}
