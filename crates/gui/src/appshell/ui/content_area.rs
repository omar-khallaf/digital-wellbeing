use gpui::prelude::*;
use gpui::*;
use gpui_component::scroll::ScrollableElement;

use crate::appshell::data::App;
use crate::appshell::domain::{LayoutTier, Tab};
use crate::theme;

impl App {
    pub(crate) fn content_area(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<'_, Self>,
        active_tab: Tab,
        tier: LayoutTier,
    ) -> AnyElement {
        div()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .p(theme::content_padding(tier))
            // Scope stays mounted across tab switches, so chart appears
            // finished inside a chart entity are not replayed on return.
            .child(gpui_component::plot::PlotAppearScope::new(
                "chart-appear-scope",
                match active_tab {
                    Tab::Dashboard => self.dashboard.clone().into_any_element(),
                    Tab::Policies => self.policies.clone().into_any_element(),
                    Tab::Reports => self.reports.clone().into_any_element(),
                },
            ))
            .into_any_element()
    }
}
