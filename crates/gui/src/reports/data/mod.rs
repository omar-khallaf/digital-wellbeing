//! Reports data layer — ViewModel builder, repository, and background flow.

mod flow;
mod repo;

pub use flow::{FlowState, spawn_reports_flow};
pub use repo::{ReportsData, ReportsRepo};

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use wellbeing_core::{AppClass, DateRange, DayEventRow};

use crate::chart::HasBarData;
use crate::dashboard::DayTimeline;
use crate::dashboard::build_day_timeline;

use super::domain::{
    DailyBar, ReportAppEntry, ReportDomainEntry, ReportTitleEntry, ReportsViewModel,
};

// ---------------------------------------------------------------------------
// ViewModel mutation method (Compose-like StateFlow pattern)
// ---------------------------------------------------------------------------

impl ReportsViewModel {
    /// Recompute ALL derived fields from the raw data in `self.data`.
    ///
    /// Call after a full fetch (daemon reconnect / manual
    /// refresh).  The `range` parameter comes from the user's selected date
    /// range (unlike the dashboard which always shows today).
    ///
    /// App and title lists now use the pre-aggregated, pre-sorted
    /// `app_summary` / `title_summary` fields from the daemon (GROUP BY +
    /// ORDER BY total_millis DESC in SQL via the generated `total_millis`
    /// column) — no GUI-side sorting or aggregation needed.
    pub fn recompute_derived(&mut self, range: DateRange) {
        let Some(mut data) = self.data.take() else {
            self.bar_chart.clear();
            self.day_timelines.clear();
            self.app_list.clear();
            self.domain_list.clear();
            self.title_list.clear();
            self.total_millis = 0;
            self.top_app = String::new();
            return;
        };

        // ── Bar chart: pre-aggregated per-date totals from SQL ────────────────
        let mut by_date: BTreeMap<String, f64> = BTreeMap::new();
        let mut total: f64 = 0.0;
        for dt in &data.daily_totals {
            let day_ms = dt.total_millis as f64;
            by_date.insert(dt.date.clone(), day_ms);
            total += day_ms;
        }

        let today = Utc::now().date_naive();
        let day_count = (range.end - range.start).num_days() as usize + 1;
        let mut bar_chart: Vec<DailyBar> = Vec::with_capacity(day_count);
        let mut cursor = range.start;
        while cursor <= range.end {
            let key = cursor.format("%Y-%m-%d").to_string();
            let millis = by_date.get(&key).copied().unwrap_or(0.0);
            bar_chart.push(DailyBar {
                date: cursor,
                hours_tracked: millis / 3_600_000.0,
                is_today: cursor == today,
            });
            cursor = cursor + chrono::Days::new(1);
        }

        // ── App list (pre-sorted by total_millis DESC from SQL) ───────────────
        let meta: HashMap<&str, &str> = data
            .app_categories
            .iter()
            .map(|ac| (ac.app_class.as_str(), ac.display_name.as_str()))
            .collect();

        let total_millis_all = data.app_summary.iter().map(|a| a.total_millis).sum::<i64>() as f64;
        let mut app_list: Vec<ReportAppEntry> = data
            .app_summary
            .iter()
            .map(|s| {
                let app_class = s.app_class.as_ref().to_string();
                let display_name = meta
                    .get(app_class.as_str())
                    .copied()
                    .unwrap_or(&app_class)
                    .to_string();
                ReportAppEntry {
                    rank: 0,
                    total_millis: s.total_millis,
                    percentage: if total_millis_all > 0.0 {
                        (s.total_millis as f64 / total_millis_all) * 100.0
                    } else {
                        0.0
                    },
                    app_class,
                    display_name,
                }
            })
            .collect();

        // Data is already sorted by SQL, just assign ranks.
        for (i, entry) in app_list.iter_mut().enumerate() {
            entry.rank = i + 1;
        }

        // ── Title list (pre-sorted by total_millis DESC from SQL) ─────────────
        let title_total: f64 = data
            .title_summary
            .iter()
            .map(|t| t.total_millis)
            .sum::<i64>() as f64;
        let mut title_list: Vec<ReportTitleEntry> = data
            .title_summary
            .iter()
            .map(|s| {
                let app_class = s.app_class.as_ref().to_string();
                let display_name = meta
                    .get(app_class.as_str())
                    .copied()
                    .unwrap_or(&app_class)
                    .to_string();
                ReportTitleEntry {
                    rank: 0,
                    app_class: display_name,
                    title: s.title.clone(),
                    total_millis: s.total_millis,
                    percentage: if title_total > 0.0 {
                        (s.total_millis as f64 / title_total) * 100.0
                    } else {
                        0.0
                    },
                }
            })
            .collect();

        // Data is already sorted by SQL, just assign ranks.
        for (i, entry) in title_list.iter_mut().enumerate() {
            entry.rank = i + 1;
        }

        // ── Domain list (pre-sorted by total_millis DESC from SQL) ────────────
        let domain_total: f64 = data
            .domain_summary
            .iter()
            .map(|d| d.total_millis)
            .sum::<i64>() as f64;
        let mut domain_list: Vec<ReportDomainEntry> = data
            .domain_summary
            .iter()
            .map(|s| ReportDomainEntry {
                rank: 0,
                domain: s.domain.to_string(),
                total_millis: s.total_millis,
                percentage: if domain_total > 0.0 {
                    (s.total_millis as f64 / domain_total) * 100.0
                } else {
                    0.0
                },
            })
            .collect();
        for (i, entry) in domain_list.iter_mut().enumerate() {
            entry.rank = i + 1;
        }

        // ── Stacked day timelines: one per day in range, ascending ────────────
        let app_names: HashMap<String, String> = data
            .app_categories
            .iter()
            .map(|ac| (ac.app_class.to_string(), ac.display_name.clone()))
            .collect();
        let day_seed = data.day_seed.clone();
        let day_timelines = build_stacked_timelines(
            &mut Arc::make_mut(&mut data).day_events,
            range,
            &app_names,
            Utc::now(),
            day_seed,
        );

        // ── Top-level KPIs ────────────────────────────────────────────────────
        let top_app = app_list
            .first()
            .map(|s| s.display_name.clone())
            .unwrap_or_else(|| "\u{2014}".into());

        self.data = Some(data);
        self.bar_chart = bar_chart;
        self.day_timelines = day_timelines;
        self.app_list = app_list;
        self.domain_list = domain_list;
        self.title_list = title_list;
        self.total_millis = total as i64;
        self.top_app = top_app;
        self.date_range = range;
    }
}

// ---------------------------------------------------------------------------
// HasBarData for DailyBar (shared chart trait)
// ---------------------------------------------------------------------------

impl HasBarData for DailyBar {
    fn date(&self) -> NaiveDate {
        self.date
    }
    fn total_millis(&self) -> f64 {
        self.hours_tracked * 3_600_000.0
    }
}

/// Build one [`DayTimeline`] per day in `range`, ascending, in a single
/// pass over `events`. The daemon's `get_day_events` query orders by
/// `timestamp ASC`, so a forward cursor partitions events into per-day
/// slices without per-day filtering or cloning (`build_day_timeline`
/// already assumed this ordering). Each day is seeded by the trailing
/// open Focus of the previous day (chained), starting from the
/// pre-range seed.
pub fn build_stacked_timelines(
    events: &mut [DayEventRow],
    range: DateRange,
    app_names: &HashMap<String, String>,
    now: DateTime<Utc>,
    seed: Option<(i64, AppClass)>,
) -> Vec<Arc<DayTimeline>> {
    #[cfg(debug_assertions)]
    debug_assert!(
        events.windows(2).all(|w| w[0].timestamp <= w[1].timestamp),
        "day_events must be pre-sorted by timestamp ASC"
    );
    let day_count = (range.end - range.start).num_days().max(0) as usize + 1;
    let mut timelines = Vec::with_capacity(day_count);
    let mut current_seed = seed;
    let mut cursor = 0usize;
    let mut day = range.start;
    while day <= range.end {
        let (day_start_ms, day_end_ms) = crate::dashboard::day_bounds_ms(day);
        while cursor < events.len() && events[cursor].timestamp < day_start_ms {
            cursor += 1;
        }
        let start = cursor;
        while cursor < events.len() && events[cursor].timestamp < day_end_ms {
            cursor += 1;
        }
        let slice = &mut events[start..cursor];
        timelines.push(Arc::new(build_day_timeline(
            slice,
            day,
            app_names,
            now,
            current_seed.clone(),
        )));
        current_seed = crate::dashboard::trailing_open_focus(&events[start..cursor], &current_seed);
        day = day + chrono::Days::new(1);
    }
    timelines
}

#[cfg(test)]
mod tests {
    use super::*;
    use wellbeing_core::{DayEventRow, EventType};

    fn row(ts: i64, event_type: EventType, app: &str) -> DayEventRow {
        DayEventRow {
            id: 0,
            timestamp: ts,
            app_class: AppClass::new(app).expect("valid app class"),
            title: wellbeing_core::WindowTitle::new(""),
            event_type,
            user_id: 0,
        }
    }

    fn ms(date: NaiveDate, h: u32) -> i64 {
        date.and_hms_opt(h, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis()
    }

    // Given events on two days with an open Focus carrying over midnight
    // When timelines are stacked over the range
    // Then each day gets its own timeline and day 2 starts with the seeded app.
    #[test]
    fn stacked_timelines_split_by_day_and_chain_seed() {
        let d1 = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let d2 = NaiveDate::from_ymd_opt(2026, 12, 9).unwrap();
        let names = HashMap::new();
        let mut events = vec![
            row(ms(d1, 23), EventType::Focus, "kitty"),
            row(ms(d2, 1), EventType::Unfocus, "kitty"),
            row(ms(d2, 2), EventType::Focus, "firefox"),
            row(ms(d2, 3), EventType::Unfocus, "firefox"),
        ];
        let range = DateRange { start: d1, end: d2 };
        let now = DateTime::from_timestamp_millis(ms(d2, 4) + 1).unwrap();

        let timelines = build_stacked_timelines(&mut events, range, &names, now, None);

        assert_eq!(timelines.len(), 2);
        assert_eq!(timelines[0].date, d1);
        assert_eq!(timelines[1].date, d2);
        // Day 2 opens with the seeded kitty block clipped to midnight.
        assert_eq!(timelines[1].blocks[0].app_class, "kitty");
        assert_eq!(timelines[1].blocks[0].start.timestamp_millis(), ms(d2, 0));
    }

    // Given a three-day range with a pre-range event, an empty middle day,
    // and a range-end event
    // When timelines are stacked
    // Then pre-range events are excluded, the empty day still carries the
    // chained open seed, and the final day closes it.
    #[test]
    fn stacked_timelines_exclude_out_of_range_and_chain_through_empty_day() {
        let d1 = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let d3 = d1 + chrono::Days::new(2);
        let names = HashMap::new();
        let mut events = vec![
            row(ms(d1, 0) - 3_600_000, EventType::Focus, "stale"),
            row(ms(d1, 23), EventType::Focus, "kitty"),
            row(ms(d3, 2), EventType::Unfocus, "kitty"),
        ];
        let range = DateRange { start: d1, end: d3 };
        let now = DateTime::from_timestamp_millis(ms(d3, 4)).unwrap();

        let timelines = build_stacked_timelines(&mut events, range, &names, now, None);

        assert_eq!(timelines.len(), 3);
        // Pre-range event never renders; day 1 opens only at the kitty focus.
        assert!(timelines[0].blocks.iter().all(|b| b.app_class != "stale"));
        // Empty middle day carries the chained seed as an open block.
        assert_eq!(timelines[1].blocks.len(), 1);
        assert_eq!(timelines[1].blocks[0].app_class, "kitty");
        assert!(timelines[1].blocks[0].end.is_none());
        // Day 3 closes the seeded interval at the unfocus.
        assert_eq!(timelines[2].blocks[0].app_class, "kitty");
        assert_eq!(
            timelines[2].blocks[0].end.unwrap().timestamp_millis(),
            ms(d3, 2)
        );
    }

    // Given an empty range day
    // When timelines are stacked
    // Then the empty day still produces a timeline with no blocks.
    #[test]
    fn stacked_timelines_include_empty_days() {
        let d1 = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let range = DateRange {
            start: d1,
            end: d1 + chrono::Days::new(2),
        };
        let now = DateTime::from_timestamp_millis(ms(d1, 4)).unwrap();

        let timelines = build_stacked_timelines(&mut [], range, &HashMap::new(), now, None);

        assert_eq!(timelines.len(), 3);
        assert!(timelines.iter().all(|t| t.blocks.is_empty()));
    }
}
