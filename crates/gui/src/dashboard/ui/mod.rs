//! Dashboard gpui rendering — all render logic, no D-Bus/data access.
//! Consumes `DashboardViewModel` from `domain.rs` built by `data.rs`.

mod charts;
mod panels;
mod screen;

pub use self::charts::*;
pub use self::panels::*;
pub use self::screen::DashboardScreen;

use std::sync::Arc;

use gpui::Axis;
use gpui::prelude::*;
use gpui::px;
use gpui::*;
use gpui_component::list::ListState;
use gpui_component::scroll::ScrollableMask;
use gpui_component::{h_flex, v_flex};

use crate::chart::{EmptyState, PieChartView};
use crate::components::{
    self as cmp, Card, DashAppsDelegate, DashDomainsDelegate, DashTitlesDelegate, StatCard,
    format_duration,
};
use crate::theme;

use super::domain::DashboardViewModel;
use super::selection::IntervalSelection;
use super::viewmodel::compute_kpis;

/// Rendered dashboard view — stateless props for one render pass,
/// constructed by `DashboardScreen` (the owning entity) per render.
/// Timeline pointer/key events reach the screen through `screen`
/// (a weak handle), upgraded and mutated only inside the handlers.
pub struct DashboardView {
    pub vm: Arc<DashboardViewModel>,
    pub apps_list: Entity<ListState<DashAppsDelegate>>,
    pub titles_list: Entity<ListState<DashTitlesDelegate>>,
    pub domains_list: Entity<ListState<DashDomainsDelegate>>,
    pub pie_app_view: Entity<PieChartView>,
    pub pie_category_view: Entity<PieChartView>,
    pub pie_domain_view: Entity<PieChartView>,
    pub screen: WeakEntity<crate::dashboard::DashboardScreen>,
    pub selection: IntervalSelection,
    pub track_bounds: charts::TrackBoundsCell,
    pub track_focus: FocusHandle,
}

impl RenderOnce for DashboardView {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let kpis = compute_kpis(&self.vm);

        v_flex()
            .gap_4()
            .child(
                h_flex()
                    .gap_4()
                    .child(
                        RenderOnce::render(
                            StatCard {
                                value: format_duration(kpis.total_millis).into(),
                                label: "Total Screen Time".into(),
                                dot_color: Some(theme::primary(cx)),
                            },
                            window,
                            cx,
                        )
                        .into_any_element(),
                    )
                    .child(
                        RenderOnce::render(
                            StatCard {
                                value: kpis.top_app.clone().into(),
                                label: format!(
                                    "Top App \u{B7} {}",
                                    format_duration(kpis.top_app_millis)
                                )
                                .into(),
                                dot_color: Some(theme::secondary(cx)),
                            },
                            window,
                            cx,
                        )
                        .into_any_element(),
                    )
                    .child(
                        RenderOnce::render(
                            StatCard {
                                value: kpis.active_blocks.to_string().into(),
                                label: "Active Blocks".into(),
                                dot_color: Some(theme::danger(cx)),
                            },
                            window,
                            cx,
                        )
                        .into_any_element(),
                    ),
            )
            .child(
                RenderOnce::render(
                    Card {
                        title: Some("Day Timeline".into()),
                        children: vec![if let Some(tl) = &self.vm.day_timeline {
                            // Timeline events are events, not render:
                            // upgrade the weak screen handle and mutate
                            // the owning entity inside each handler.
                            let hover_screen = self.screen.clone();
                            let on_hover: BlockKeyHandler = Arc::new(move |key, app| {
                                if let Some(screen) = hover_screen.upgrade() {
                                    screen.update(app, |screen, cx| {
                                        screen.set_timeline_preview(key, cx)
                                    });
                                }
                            });
                            let leave_screen = self.screen.clone();
                            let on_leave: crate::dashboard::BlockLeaveHandler =
                                Arc::new(move |date, app| {
                                    if let Some(screen) = leave_screen.upgrade() {
                                        screen.update(app, |screen, cx| {
                                            screen.leave_timeline(date, cx)
                                        });
                                    }
                                });
                            let press_screen = self.screen.clone();
                            let on_press: BlockKeyHandler = Arc::new(move |key, app| {
                                if let Some(screen) = press_screen.upgrade() {
                                    screen.update(app, |screen, cx| {
                                        screen.press_timeline_block(key, cx)
                                    });
                                }
                            });
                            let escape_screen = self.screen.clone();
                            let on_escape: Arc<dyn Fn(&mut App)> = Arc::new(move |app| {
                                if let Some(screen) = escape_screen.upgrade() {
                                    screen.update(app, |screen, cx| screen.clear_timeline_pin(cx));
                                }
                            });
                            RenderOnce::render(
                                DayTimelineChart {
                                    timeline: tl.clone(),
                                    active: self.selection.active().cloned(),
                                    interaction: TimelineTrackInteraction {
                                        element_id: format!("timeline-track-dashboard-{}", tl.date)
                                            .into(),
                                        bounds: self.track_bounds.clone(),
                                        focus_handle: self.track_focus.clone(),
                                        on_hover,
                                        on_leave,
                                        on_press,
                                        on_escape,
                                    },
                                },
                                window,
                                cx,
                            )
                            .into_any_element()
                        } else {
                            RenderOnce::render(
                                EmptyState {
                                    message: "No timeline data for this day.".into(),
                                },
                                window,
                                cx,
                            )
                            .into_any_element()
                        }],
                    },
                    window,
                    cx,
                )
                .into_any_element(),
            )
            .child(
                v_flex()
                    .gap_4()
                    .child(
                        RenderOnce::render(
                            Card {
                                title: Some("By App".into()),
                                children: vec![self.pie_app_view.clone().into_any_element()],
                            },
                            window,
                            cx,
                        )
                        .into_any_element(),
                    )
                    .child(
                        RenderOnce::render(
                            Card {
                                title: Some("By Category".into()),
                                children: vec![self.pie_category_view.clone().into_any_element()],
                            },
                            window,
                            cx,
                        )
                        .into_any_element(),
                    )
                    .child(
                        RenderOnce::render(
                            Card {
                                title: Some("By Domain".into()),
                                children: vec![self.pie_domain_view.clone().into_any_element()],
                            },
                            window,
                            cx,
                        )
                        .into_any_element(),
                    ),
            )
            .child(
                RenderOnce::render(
                    Card {
                        title: Some("Top Apps".into()),
                        children: vec![
                            div()
                                .relative()
                                .h(px(280.0))
                                .child(cmp::List::new(&self.apps_list))
                                .child(
                                    ScrollableMask::new(
                                        Axis::Vertical,
                                        self.apps_list.read(cx).scroll_handle(),
                                    )
                                    .id("dash-apps-scroll-mask"),
                                )
                                .into_any_element(),
                        ],
                    },
                    window,
                    cx,
                )
                .into_any_element(),
            )
            .child(
                RenderOnce::render(
                    Card {
                        title: Some("Top Titles".into()),
                        children: vec![
                            div()
                                .relative()
                                .h(px(280.0))
                                .child(cmp::List::new(&self.titles_list))
                                .child(
                                    ScrollableMask::new(
                                        Axis::Vertical,
                                        self.titles_list.read(cx).scroll_handle(),
                                    )
                                    .id("dash-titles-scroll-mask"),
                                )
                                .into_any_element(),
                        ],
                    },
                    window,
                    cx,
                )
                .into_any_element(),
            )
            .child(
                RenderOnce::render(
                    Card {
                        title: Some("Top Domains".into()),
                        children: vec![
                            div()
                                .relative()
                                .h(px(280.0))
                                .child(cmp::List::new(&self.domains_list))
                                .child(
                                    ScrollableMask::new(
                                        Axis::Vertical,
                                        self.domains_list.read(cx).scroll_handle(),
                                    )
                                    .id("dash-domains-scroll-mask"),
                                )
                                .into_any_element(),
                        ],
                    },
                    window,
                    cx,
                )
                .into_any_element(),
            )
            .when(!self.vm.block_cards.is_empty(), |el| {
                el.child(
                    RenderOnce::render(
                        Card {
                            title: Some("Currently Blocked".into()),
                            children: self
                                .vm
                                .block_cards
                                .iter()
                                .map(|c| {
                                    RenderOnce::render(BlockCard { info: c.clone() }, window, cx)
                                        .into_any_element()
                                })
                                .collect::<Vec<_>>(),
                        },
                        window,
                        cx,
                    )
                    .into_any_element(),
                )
            })
            .when(!self.vm.domain_block_cards.is_empty(), |el| {
                el.child(
                    RenderOnce::render(
                        Card {
                            title: Some("Blocked Domains".into()),
                            children: self
                                .vm
                                .domain_block_cards
                                .iter()
                                .map(|c| {
                                    RenderOnce::render(
                                        DomainBlockCard { info: c.clone() },
                                        window,
                                        cx,
                                    )
                                    .into_any_element()
                                })
                                .collect::<Vec<_>>(),
                        },
                        window,
                        cx,
                    )
                    .into_any_element(),
                )
            })
    }
}
