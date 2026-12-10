use gpui::prelude::*;
use gpui::*;
use gpui_component::scroll::ScrollableElement;

use crate::appshell::data::App;
use crate::appshell::domain::Tab;
use crate::theme::sp;

use super::content::PoliciesContent;

impl App {
    pub(crate) fn content_area(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
        active_tab: Tab,
    ) -> AnyElement {
        div()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .p(sp::LG)
            // Scope stays mounted across tab switches, so chart appears
            // finished inside a chart entity are not replayed on return.
            .child(gpui_component::plot::PlotAppearScope::new(
                "chart-appear-scope",
                match active_tab {
                    Tab::Dashboard => self.dashboard.clone().into_any_element(),
                    Tab::Policies => {
                        let entity = cx.entity();
                        let vm = self.policies_vm.clone();
                        let pol_list = self.pol_list.clone();
                        let editor_slot = vm.as_ref().map(|vm| {
                            self.render_editor(window, cx, vm, entity.clone())
                                .into_any_element()
                        });
                        RenderOnce::render(
                            PoliciesContent {
                                vm,
                                pol_list,
                                entity,
                                editor_slot,
                            },
                            window,
                            cx,
                        )
                        .into_any_element()
                    }
                    Tab::Reports => self.reports.clone().into_any_element(),
                },
            ))
            .into_any_element()
    }
}
