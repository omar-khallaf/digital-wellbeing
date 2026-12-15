//! Policies gpui rendering — composes reusable components from
//! `crate::components::*` and keeps policy-specific editor logic here.
//!
//! `PoliciesScreen` (`screen.rs`) owns the VM and the list; the
//! policy editor entity (`editor/mod.rs`) owns all editor state;
//! this module holds the stateless per-render view body and the
//! shared empty hint.

mod editor;
mod screen;

pub use editor::PolicyEditor;
pub use screen::PoliciesScreen;

use std::sync::Arc;

use gpui::prelude::*;
use gpui::*;
use gpui_component::list::ListState;
use gpui_component::v_flex;

use crate::components::{CategoriesSection, PolListDelegate, PolicyHeader, PolicyListCard};
use crate::theme::{self, sp};

use super::domain::PoliciesViewModel;

/// Rendered policies view — stateless props for one render pass,
/// constructed by `PoliciesScreen` (the owning entity) per render.
/// The editor is a child entity (`PolicyEditor`, strong-owned by the
/// screen); header clicks reach the screen through `screen` (a weak
/// handle).
pub struct PoliciesView {
    pub tier: crate::appshell::LayoutTier,
    pub vm: Arc<PoliciesViewModel>,
    pub pol_list: Entity<ListState<PolListDelegate>>,
    pub editor: Entity<PolicyEditor>,
    pub screen: WeakEntity<PoliciesScreen>,
}

impl RenderOnce for PoliciesView {
    fn render(self, window: &mut Window, cx: &mut gpui::App) -> impl IntoElement {
        // Wide caps the editor form at ~560px so it does not stretch
        // unbounded with the window; the column stays single-column.
        // No `.cached()`: the editor's height is content-driven.
        let editor: AnyElement = if self.tier.is_wide() {
            div()
                .max_w(gpui::px(560.0))
                .child(self.editor.clone().into_any_element())
                .into_any_element()
        } else {
            self.editor.clone().into_any_element()
        };
        v_flex()
            .gap_4()
            .child(
                RenderOnce::render(
                    PolicyHeader {
                        count: self.vm.policies.len(),
                        screen: self.screen.clone(),
                    },
                    window,
                    cx,
                )
                .into_any_element(),
            )
            .child(
                RenderOnce::render(
                    PolicyListCard {
                        pol_list: self.pol_list.clone(),
                    },
                    window,
                    cx,
                )
                .into_any_element(),
            )
            .child(editor)
            .child(
                RenderOnce::render(
                    CategoriesSection {
                        categories: self.vm.categories.clone(),
                    },
                    window,
                    cx,
                )
                .into_any_element(),
            )
            .into_any_element()
    }
}

/// Small hint text used by the editor when no policy is selected.
#[cfg(feature = "gui-gpui")]
pub struct EmptyHint {
    pub message: SharedString,
}

#[cfg(feature = "gui-gpui")]
impl RenderOnce for EmptyHint {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        div()
            .py(sp::MD)
            .text_sm()
            .text_color(theme::text_muted(cx))
            .child(self.message)
            .into_any_element()
    }
}
