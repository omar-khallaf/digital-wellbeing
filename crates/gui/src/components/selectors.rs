//! Date-range selector component — kit segmented presets + range DatePicker.
//!
//! Presets (7d/14d/30d/90d/Custom) are a kit `TabBar` in segmented variant.
//! Custom ranges use a single kit range `DatePicker`; the picker only
//! emits `DatePickerEvent::Change` for complete ranges (pinned-rev
//! `date_picker.rs` `emit_change` gates on `date.is_complete()`), which
//! the owner stores as a pending range. Apply is enabled only when a
//! complete range is pending.

use std::sync::Arc;

use chrono::NaiveDate;
use gpui::prelude::*;
use gpui::*;
use gpui_component::Disableable;
use gpui_component::Sizable;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::date_picker::DatePicker;
use gpui_component::h_flex;
use gpui_component::tab::{Tab, TabBar};
use wellbeing_core::DateRange;

/// Callback for date range selection changes.
type OnChangeFn = Arc<dyn Fn(DateRange, &mut App)>;
/// Callback for toggle actions (e.g. show/hide custom range).
type OnToggleFn = Arc<dyn Fn(&mut App)>;

const PRESET_DAYS: [u32; 4] = [7, 14, 30, 90];
const PRESET_LABELS: [&str; 4] = ["7d", "14d", "30d", "90d"];
/// Tab index of the Custom tab.
const CUSTOM_INDEX: usize = 4;

/// Convert a kit `jiff::civil::Date` to chrono at the boundary.
pub fn civil_to_naive(date: jiff::civil::Date) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(date.year() as i32, date.month() as u32, date.day() as u32)
}

/// Time range selector: segmented presets plus, when Custom is active, a
/// range date picker and an Apply button enabled only for a complete range.
pub struct TimeRangeSelector {
    pub selected: DateRange,
    pub show_custom: bool,
    pub date_picker: Option<Entity<gpui_component::date_picker::DatePickerState>>,
    pub apply_enabled: bool,
    pub on_change: OnChangeFn,
    pub on_toggle_custom: OnToggleFn,
    pub on_apply_custom: OnToggleFn,
}

impl RenderOnce for TimeRangeSelector {
    fn render(self, _: &mut Window, _cx: &mut App) -> impl IntoElement {
        let tabs: Vec<Tab> = PRESET_LABELS
            .iter()
            .map(|label| Tab::new().label(*label))
            .chain(std::iter::once(Tab::new().label("Custom")))
            .collect();

        let selected_index = if self.show_custom {
            Some(CUSTOM_INDEX)
        } else {
            PRESET_DAYS
                .iter()
                .position(|days| self.selected == DateRange::last_n_days(*days))
        };

        let oc = self.on_change.clone();
        let toggle = self.on_toggle_custom.clone();
        let mut bar = TabBar::new("time-range-tabs")
            .segmented()
            .small()
            .on_click(move |index: &usize, _window, app: &mut App| {
                if *index == CUSTOM_INDEX {
                    (toggle.as_ref())(app);
                } else if let Some(days) = PRESET_DAYS.get(*index) {
                    (oc.as_ref())(DateRange::last_n_days(*days), app);
                }
            })
            .children(tabs);
        if let Some(ix) = selected_index {
            bar = bar.selected_index(ix);
        }

        let custom_picker: Option<AnyElement> = if self.show_custom {
            self.date_picker.as_ref().map(|picker| {
                h_flex()
                    .gap_2()
                    .items_center()
                    // The kit DatePicker root is `w_full` + `flex_none`
                    // (pinned date_picker.rs), so unwrapped it claims the
                    // whole row and pushes its siblings off-screen. The
                    // wrapper takes the remaining space and can shrink;
                    // Apply keeps its intrinsic width beside it.
                    .child(
                        div().flex_1().min_w_0().child(
                            DatePicker::new(picker)
                                .number_of_months(2)
                                .placeholder("Select range")
                                .cleanable(true),
                        ),
                    )
                    .child({
                        let apply = self.on_apply_custom.clone();
                        Button::new("apply-custom-range")
                            .label("Apply")
                            .primary()
                            .flex_shrink_0()
                            .disabled(!self.apply_enabled)
                            .on_click(move |_, _, app| (apply.as_ref())(app))
                    })
                    .into_any_element()
            })
        } else {
            None
        };

        // Tabs on the first line; the picker + Apply get their own row so
        // they stay reachable at narrow window widths.
        gpui_component::v_flex()
            .gap_2()
            .child(bar)
            .when_some(custom_picker, |el, picker| el.child(picker))
            .into_any_element()
    }
}
