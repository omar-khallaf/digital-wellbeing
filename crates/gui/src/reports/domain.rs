//! Reports domain types — pure data structures, no gpui dependency.

use std::sync::Arc;

use chrono::NaiveDate;
use wellbeing_core::DateRange;

use super::data::ReportsData;
use crate::dashboard::DayTimeline;

/// One bar in the reports daily bar chart — one per day, height = hours tracked.
#[derive(Debug, Clone, PartialEq)]
pub struct DailyBar {
    pub date: NaiveDate,
    /// Total focus hours for this day (hourly millis / 3_600_000).
    pub hours_tracked: f64,
    pub is_today: bool,
}

/// A single row in the reports all-apps list.
#[derive(Debug, Clone, PartialEq)]
pub struct ReportAppEntry {
    pub rank: usize,
    pub app_class: String,
    pub display_name: String,
    pub total_millis: i64,
    pub percentage: f64,
}

/// A single row in the reports all-domains list, keyed by domain string.
#[derive(Debug, Clone, PartialEq)]
pub struct ReportDomainEntry {
    pub rank: usize,
    pub domain: String,
    pub total_millis: i64,
    pub percentage: f64,
}

/// A single row in the reports all-titles list.
#[derive(Debug, Clone, PartialEq)]
pub struct ReportTitleEntry {
    pub rank: usize,
    pub app_class: String,
    pub title: String,
    pub total_millis: i64,
    pub percentage: f64,
}

/// ViewModel for the reports screen.
///
/// Acts like a Compose ViewModel with `StateFlow` — raw data persists in
/// `self.data` and derived fields are recomputed via `recompute_derived()`.
#[derive(Debug, Clone, PartialEq)]
pub struct ReportsViewModel {
    /// Raw data bundle (like `MutableStateFlow<ReportsData?>`).
    /// `None` before the first successful fetch.
    pub data: Option<Arc<ReportsData>>,
    pub date_range: DateRange,
    pub bar_chart: Vec<DailyBar>,
    /// One timeline per day in `date_range`, ascending (stacked rows).
    pub day_timelines: Vec<Arc<DayTimeline>>,
    pub app_list: Vec<ReportAppEntry>,
    pub domain_list: Vec<ReportDomainEntry>,
    pub title_list: Vec<ReportTitleEntry>,
    pub total_millis: i64,
    pub top_app: String,
}

impl Default for ReportsViewModel {
    fn default() -> Self {
        Self {
            data: None,
            date_range: DateRange {
                start: NaiveDate::default(),
                end: NaiveDate::default(),
            },
            bar_chart: Vec::new(),
            day_timelines: Vec::new(),
            app_list: Vec::new(),
            domain_list: Vec::new(),
            title_list: Vec::new(),
            total_millis: 0,
            top_app: String::new(),
        }
    }
}
