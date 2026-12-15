//! Dashboard ViewModel — transforms D-Bus data into UI state.
//!
//! Pure functions with no gpui or async dependencies.  `DashboardViewModel`
//! methods mutate the VM in-place, like a Compose ViewModel with StateFlow.
//!
//! App/title lists now use the pre-aggregated `app_summary` / `title_summary`
//! from the daemon (GROUP BY + ORDER BY total_millis DESC in SQL via the
//! generated `total_millis` column) — no GUI-side sorting or aggregation.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use wellbeing_core::{
    AppCategoryRow, AppUsageSummary, BlockedAppEntry, BlockedDomainEntry, Category,
    CategoryUsageSummary, DateRange, DomainUsageSummary, TitleUsageSummary,
};

use super::domain::{
    AppListEntry, BlockCardInfo, DashboardViewModel, DomainBlockCardInfo, DomainListEntry, Kpis,
    TitleListEntry,
};
use crate::chart::Slice;
use crate::dashboard::timeline::build_day_timeline;

// ---------------------------------------------------------------------------
// ViewModel mutation methods (Compose-like StateFlow pattern)
// ---------------------------------------------------------------------------

impl DashboardViewModel {
    /// Recompute ALL derived fields from the raw data in `self.data`.
    ///
    /// Call after a full fetch (daemon reconnect / manual
    /// refresh).  Mutates `day_events` in-place (sorts into timeline order).
    pub fn recompute_derived(&mut self) {
        // Cheap Arc clone for reads; derived fields are written on
        // `self` without holding a borrow into `self.data`.
        let Some(data) = self.data.clone() else {
            self.clear_derived();
            return;
        };

        let app_names: HashMap<String, String> = data
            .app_categories
            .iter()
            .map(|ac| (ac.app_class.to_string(), ac.display_name.clone()))
            .collect();

        // Pie charts use pre-aggregated summaries from SQL. Slices are
        // Arc-wrapped so per-render panel construction clones pointers,
        // not slice strings.
        self.pie_app = build_app_slices(&data.app_summary, &data.app_categories)
            .into_iter()
            .map(Arc::new)
            .collect();
        self.pie_category = build_category_slices(&data.category_summary, &data.categories)
            .into_iter()
            .map(Arc::new)
            .collect();
        self.pie_domain = build_domain_slices(&data.domain_summary)
            .into_iter()
            .map(Arc::new)
            .collect();
        // Top apps/titles use pre-aggregated, pre-sorted data from daemon
        self.top_apps =
            build_top_apps_from_summary(&data.app_summary, &data.app_categories, &data.blocked);
        self.top_titles = build_top_titles_from_summary(&data.title_summary);
        self.top_domains = build_top_domains_from_summary(&data.domain_summary);
        self.block_cards = build_block_cards(&data.blocked, &app_names);
        self.domain_block_cards = build_domain_block_cards(&data.blocked_domains);
        self.bridge_connected = data.bridge_connected;

        let now = Utc::now();
        let today = now.date_naive();
        let seed = data.day_seed.clone();
        // Release the local Arc clone so the make_mut below copies only
        // when a published snapshot still shares the Arc (COW), instead
        // of deep-cloning on every recompute.
        drop(data);
        // build_day_timeline sorts day_events in place.
        let timeline = self.data.as_mut().map(|data_arc| {
            Arc::new(build_day_timeline(
                &mut Arc::make_mut(data_arc).day_events,
                today,
                &app_names,
                now,
                seed,
            ))
        });
        self.day_timeline = timeline;
        self.date_range = DateRange {
            start: today,
            end: today,
        };
    }

    /// Fast path — only recompute `block_cards` from `data.blocked`.
    ///
    /// Call after `app_blocked` signal.  Leaves all other derived
    /// fields untouched (they're still fresh from the last full fetch).
    pub fn recompute_blocked(&mut self) {
        let Some(data) = self.data.clone() else {
            return;
        };

        let app_names: HashMap<String, String> = data
            .app_categories
            .iter()
            .map(|ac| (ac.app_class.to_string(), ac.display_name.clone()))
            .collect();

        self.block_cards = build_block_cards(&data.blocked, &app_names);
        self.domain_block_cards = build_domain_block_cards(&data.blocked_domains);
    }

    fn clear_derived(&mut self) {
        self.pie_app.clear();
        self.pie_category.clear();
        self.pie_domain.clear();
        self.top_apps.clear();
        self.top_titles.clear();
        self.top_domains.clear();
        self.block_cards.clear();
        self.domain_block_cards.clear();
        self.bridge_connected = false;
        self.day_timeline = None;
    }
}

// ---------------------------------------------------------------------------
// Block card builder (extracted for use by both recompute paths)
// ---------------------------------------------------------------------------

pub fn build_block_cards(
    blocked: &[BlockedAppEntry],
    app_names: &HashMap<String, String>,
) -> Vec<BlockCardInfo> {
    blocked
        .iter()
        .map(|b| BlockCardInfo {
            app_class: b.app_class.to_string(),
            display_name: app_names
                .get(b.app_class.as_str())
                .cloned()
                .unwrap_or_default(),
            blocked_since: DateTime::from_timestamp_millis(b.blocked_since as i64)
                .unwrap_or(Utc::now()),
        })
        .collect()
}

/// Domain counterpart of [`build_block_cards`]: the blocked domain itself
/// is the display name (no app-name lookup for domains).
pub fn build_domain_block_cards(blocked: &[BlockedDomainEntry]) -> Vec<DomainBlockCardInfo> {
    blocked
        .iter()
        .map(|b| DomainBlockCardInfo {
            domain: b.domain.to_string(),
            blocked_since: DateTime::from_timestamp_millis(b.blocked_since as i64)
                .unwrap_or(Utc::now()),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Pure computation helpers (unchanged)
// ---------------------------------------------------------------------------

/// Largest number of named slices per pie; the remainder aggregates
/// into one "Other" slice so slice counts (and per-paint work) stay
/// bounded regardless of how many apps/categories exist.
const MAX_PIE_SLICES: usize = 8;

/// Tail share past [`MAX_PIE_SLICES`] of `total`, as
/// `(percentage, total_millis)`. Callers pass the tail's
/// `total_millis` values (input order) so both values derive from the
/// same sum instead of materializing tail slices.
fn tail_other(tail_millis: impl Iterator<Item = i64>, total: f64) -> (f64, i64) {
    let tail_millis: i64 = tail_millis.sum();
    (tail_millis as f64 / total * 100.0, tail_millis)
}

/// Append the trailing "Other" slice when `other` is `Some` (input had
/// a tail past [`MAX_PIE_SLICES`]). `slices` holds only the first
/// [`MAX_PIE_SLICES`] entries, in input order.
fn cap_slices(mut slices: Vec<Slice>, other: Option<(f64, i64)>) -> Vec<Slice> {
    if let Some((percentage, total_millis)) = other {
        slices.push(Slice {
            app_class: "Other".into(),
            display_name: "Other".into(),
            color_hsla: None,
            percentage,
            total_millis,
            other: true,
        });
    }
    slices
}

fn build_app_slices(
    app_summary: &[AppUsageSummary],
    app_categories: &[AppCategoryRow],
) -> Vec<Slice> {
    if app_summary.is_empty() {
        return Vec::new();
    }

    let total: f64 = app_summary.iter().map(|s| s.total_millis as f64).sum();
    if total <= 0.0 {
        return Vec::new();
    }

    let meta: HashMap<&str, &str> = app_categories
        .iter()
        .map(|ac| (ac.app_class.as_str(), ac.display_name.as_str()))
        .collect();

    // Input is pre-sorted by total_millis DESC (daemon SQL
    // `ORDER BY total DESC`), and percentage is monotonic in
    // total_millis under the common `total` denominator, so the first
    // MAX_PIE_SLICES entries are the top slices — equal totals keep
    // input order.
    let mut slices: Vec<Slice> = Vec::with_capacity(app_summary.len().min(MAX_PIE_SLICES));
    slices.extend(app_summary.iter().take(MAX_PIE_SLICES).map(|s| {
        let app_class = s.app_class.as_ref().to_string();
        let display_name = meta
            .get(app_class.as_str())
            .copied()
            .unwrap_or(&app_class)
            .to_string();
        Slice {
            percentage: (s.total_millis as f64 / total) * 100.0,
            total_millis: s.total_millis,
            app_class,
            display_name,
            color_hsla: None,
            other: false,
        }
    }));

    let other = (app_summary.len() > MAX_PIE_SLICES).then(|| {
        tail_other(
            app_summary
                .iter()
                .skip(MAX_PIE_SLICES)
                .map(|s| s.total_millis),
            total,
        )
    });
    cap_slices(slices, other)
}

fn build_category_slices(
    category_summary: &[CategoryUsageSummary],
    categories: &[Category],
) -> Vec<Slice> {
    if category_summary.is_empty() {
        return Vec::new();
    }

    let total: f64 = category_summary.iter().map(|s| s.total_millis as f64).sum();
    if total <= 0.0 {
        return Vec::new();
    }

    let cat_color: HashMap<&str, &str> = categories.iter().map(|c| (c.name(), c.color())).collect();

    // Pre-sorted by total_millis DESC in daemon SQL (see
    // build_app_slices): take the first MAX_PIE_SLICES in input order.
    let mut slices: Vec<Slice> = Vec::with_capacity(category_summary.len().min(MAX_PIE_SLICES));
    slices.extend(category_summary.iter().take(MAX_PIE_SLICES).map(|s| {
        let cat_name = s.category.name();
        let color = cat_color
            .get(cat_name)
            .map(|c| c.to_string())
            .unwrap_or_default();
        Slice {
            percentage: (s.total_millis as f64 / total) * 100.0,
            total_millis: s.total_millis,
            app_class: cat_name.to_owned(),
            display_name: cat_name.to_owned(),
            color_hsla: crate::theme::parse_hex(&color),
            other: false,
        }
    }));

    let other = (category_summary.len() > MAX_PIE_SLICES).then(|| {
        tail_other(
            category_summary
                .iter()
                .skip(MAX_PIE_SLICES)
                .map(|s| s.total_millis),
            total,
        )
    });
    cap_slices(slices, other)
}

fn build_domain_slices(domain_summary: &[DomainUsageSummary]) -> Vec<Slice> {
    if domain_summary.is_empty() {
        return Vec::new();
    }

    let total: f64 = domain_summary.iter().map(|s| s.total_millis as f64).sum();
    if total <= 0.0 {
        return Vec::new();
    }

    // Pre-sorted by total_millis DESC in daemon SQL (see
    // build_app_slices): take the first MAX_PIE_SLICES in input order.
    let mut slices: Vec<Slice> = Vec::with_capacity(domain_summary.len().min(MAX_PIE_SLICES));
    slices.extend(domain_summary.iter().take(MAX_PIE_SLICES).map(|s| {
        let domain = s.domain.to_string();
        Slice {
            percentage: (s.total_millis as f64 / total) * 100.0,
            total_millis: s.total_millis,
            app_class: domain.clone(),
            display_name: domain,
            color_hsla: None,
            other: false,
        }
    }));

    let other = (domain_summary.len() > MAX_PIE_SLICES).then(|| {
        tail_other(
            domain_summary
                .iter()
                .skip(MAX_PIE_SLICES)
                .map(|s| s.total_millis),
            total,
        )
    });
    cap_slices(slices, other)
}

/// Build top-10 apps from pre-aggregated, pre-sorted daemon data.
///
/// `app_summary` is already grouped and sorted by total_millis DESC in SQL
/// (using the generated `total_millis` column).  No GUI-side sorting or
/// HashMap aggregation needed — just display-name lookup, percentage
/// computation, and truncation to 10.
fn build_top_apps_from_summary(
    app_summary: &[AppUsageSummary],
    app_categories: &[AppCategoryRow],
    blocked: &[BlockedAppEntry],
) -> Vec<AppListEntry> {
    if app_summary.is_empty() {
        return Vec::new();
    }

    let app_meta: HashMap<&str, (&str, Option<String>)> = app_categories
        .iter()
        .map(|ac| {
            let color = if (ac.category as u8) > 0 {
                Some(format!("cat_{}", ac.category as u8))
            } else {
                None
            };
            (ac.app_class.as_str(), (ac.display_name.as_str(), color))
        })
        .collect();

    let blocked_set: std::collections::HashSet<&str> =
        blocked.iter().map(|b| b.app_class.as_ref()).collect();

    let grand_total: f64 = app_summary.iter().map(|a| a.total_millis).sum::<i64>() as f64;
    if grand_total <= 0.0 {
        return Vec::new();
    }

    // Data is already sorted by SQL (total_millis DESC), rank on iteration.
    app_summary
        .iter()
        .take(10) // LIMIT 10
        .enumerate()
        .map(|(i, s)| {
            let app_class = s.app_class.as_ref().to_string();
            let (display_name, category_color) = app_meta
                .get(app_class.as_str())
                .map(|(name, color)| (name.to_string(), color.clone()))
                .unwrap_or_else(|| (app_class.clone(), None));
            AppListEntry {
                rank: i + 1,
                total_millis: s.total_millis,
                percentage: (s.total_millis as f64 / grand_total) * 100.0,
                app_class: app_class.clone(),
                display_name,
                category_color,
                is_blocked: blocked_set.contains(app_class.as_str()),
            }
        })
        .collect()
}

/// Build top-10 titles from pre-aggregated, pre-sorted daemon data.
///
/// `title_summary` is already grouped and sorted by total_millis DESC in SQL.
fn build_top_titles_from_summary(title_summary: &[TitleUsageSummary]) -> Vec<TitleListEntry> {
    if title_summary.is_empty() {
        return Vec::new();
    }

    let grand_total: f64 = title_summary.iter().map(|t| t.total_millis).sum::<i64>() as f64;
    if grand_total <= 0.0 {
        return Vec::new();
    }

    // Data is already sorted by SQL, rank on iteration.
    title_summary
        .iter()
        .take(10) // LIMIT 10
        .enumerate()
        .map(|(i, s)| TitleListEntry {
            rank: i + 1,
            app_class: s.app_class.as_ref().to_string(),
            title: s.title.clone(),
            total_millis: s.total_millis,
            percentage: (s.total_millis as f64 / grand_total) * 100.0,
        })
        .collect()
}

/// Build top-10 domains from pre-aggregated, pre-sorted daemon data.
///
/// `domain_summary` is already grouped and sorted by total_millis DESC in SQL.
fn build_top_domains_from_summary(domain_summary: &[DomainUsageSummary]) -> Vec<DomainListEntry> {
    if domain_summary.is_empty() {
        return Vec::new();
    }

    let grand_total: f64 = domain_summary.iter().map(|d| d.total_millis).sum::<i64>() as f64;
    if grand_total <= 0.0 {
        return Vec::new();
    }

    // Data is already sorted by SQL, rank on iteration.
    domain_summary
        .iter()
        .take(10) // LIMIT 10
        .enumerate()
        .map(|(i, s)| DomainListEntry {
            rank: i + 1,
            domain: s.domain.to_string(),
            total_millis: s.total_millis,
            percentage: (s.total_millis as f64 / grand_total) * 100.0,
        })
        .collect()
}

/// Compute the KPI summary for the stat row.
pub fn compute_kpis(vm: &DashboardViewModel) -> Kpis {
    let total_millis: i64 = vm.top_apps.iter().map(|a| a.total_millis).sum();
    let top = vm.top_apps.first();
    Kpis {
        total_millis,
        top_app: top
            .map(|t| t.display_name.clone())
            .unwrap_or_else(|| "\u{2014}".into()),
        top_app_millis: top.map(|t| t.total_millis).unwrap_or(0),
        active_blocks: vm.block_cards.len() + vm.domain_block_cards.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wellbeing_core::{BlockReason, DomainPattern, DomainUsageSummary, PolicyId};

    // Given blocked-domain entries from the daemon
    // When build_domain_block_cards maps them
    // Then each card carries the domain string and blocked_since instant.
    #[test]
    fn domain_block_cards_carry_domain_and_since() {
        let blocked = vec![BlockedDomainEntry {
            domain: DomainPattern::new("youtube.com").expect("valid domain"),
            policy_id: PolicyId(7),
            reason: BlockReason::DomainBlock,
            blocked_since: 1_700_000_000_000,
        }];

        let cards = build_domain_block_cards(&blocked);

        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].domain, "youtube.com");
        assert_eq!(cards[0].blocked_since.timestamp_millis(), 1_700_000_000_000);
    }

    fn app_summary(total_millis: i64, name: &str) -> AppUsageSummary {
        AppUsageSummary {
            app_class: wellbeing_core::AppClass::new(name).expect("valid app class"),
            total_millis,
        }
    }

    // Given more distinct apps than the pie cap
    // When app slices are built
    // Then only the top 8 appear plus one aggregated "Other" slice, and
    // percentages still sum to ~100.
    #[test]
    fn app_slices_cap_at_top_eight_plus_other() {
        let summary: Vec<AppUsageSummary> = (0..10)
            .map(|i| app_summary(100 - i * 5, &format!("app{i}")))
            .collect();

        let slices = build_app_slices(&summary, &[]);

        assert_eq!(slices.len(), 9);
        assert_eq!(slices[8].display_name, "Other");
        assert!(slices[8].other);
        let total: f64 = slices.iter().map(|s| s.percentage).sum();
        assert!((total - 100.0).abs() < 0.001, "percentages sum to {total}");
        // Tail (60 + 55 of 775 total) aggregates into Other.
        let expected_other = (60.0 + 55.0) / 775.0 * 100.0;
        assert!((slices[8].percentage - expected_other).abs() < 0.001);
        // Per-slice millis carry through; Other sums the tail.
        assert_eq!(slices[0].total_millis, 100);
        assert_eq!(slices[8].total_millis, 60 + 55);
        let total_millis: i64 = slices.iter().map(|s| s.total_millis).sum();
        assert_eq!(total_millis, 775);
    }

    // Given fewer apps than the pie cap
    // When app slices are built
    // Then slices pass through unchanged (no synthetic Other slice).
    #[test]
    fn app_slices_under_cap_unchanged() {
        let summary = vec![
            app_summary(300, "alpha"),
            app_summary(200, "beta"),
            app_summary(100, "gamma"),
        ];

        let slices = build_app_slices(&summary, &[]);

        assert_eq!(slices.len(), 3);
        assert!(slices.iter().all(|s| !s.other));
        assert_eq!(slices[0].display_name, "alpha");
    }

    fn domain_summary(total_millis: i64, host: &str) -> DomainUsageSummary {
        DomainUsageSummary {
            domain: DomainPattern::new(host).expect("valid domain"),
            total_millis,
        }
    }

    // Given more distinct domains than the pie cap
    // When domain slices are built
    // Then only the top 8 appear plus one aggregated "Other" slice, the
    // domain string is both app_class and display_name, and percentages
    // (of the domain grand total) still sum to ~100.
    #[test]
    fn domain_slices_cap_at_top_eight_plus_other() {
        let summary: Vec<DomainUsageSummary> = (0..10)
            .map(|i| domain_summary(100 - i * 5, &format!("host{i}.com")))
            .collect();

        let slices = build_domain_slices(&summary);

        assert_eq!(slices.len(), 9);
        assert_eq!(slices[0].app_class, "host0.com");
        assert_eq!(slices[0].display_name, "host0.com");
        assert_eq!(slices[8].display_name, "Other");
        assert!(slices[8].other);
        let total: f64 = slices.iter().map(|s| s.percentage).sum();
        assert!((total - 100.0).abs() < 0.001, "percentages sum to {total}");
        // Tail (60 + 55 of 775 total) aggregates into Other.
        let expected_other = (60.0 + 55.0) / 775.0 * 100.0;
        assert!((slices[8].percentage - expected_other).abs() < 0.001);
        assert_eq!(slices[0].total_millis, 100);
        assert_eq!(slices[8].total_millis, 60 + 55);
    }

    // Given fewer domains than the pie cap
    // When domain slices are built
    // Then slices pass through unchanged (no synthetic Other slice) and
    // percentages are of the domain total (300 of 600 = 50%).
    #[test]
    fn domain_slices_under_cap_unchanged() {
        let summary = vec![
            domain_summary(300, "youtube.com"),
            domain_summary(200, "github.com"),
            domain_summary(100, "example.com"),
        ];

        let slices = build_domain_slices(&summary);

        assert_eq!(slices.len(), 3);
        assert!(slices.iter().all(|s| !s.other));
        assert_eq!(slices[0].display_name, "youtube.com");
        assert!((slices[0].percentage - 50.0).abs() < 0.001);
    }

    // Given more domains than the list cap, pre-sorted by total_millis DESC
    // When the top-domains list is built
    // Then it is truncated to 10 with ranks 1..=10, and percentages use
    // the domain grand total (all 12 rows: 7800 millis), not the top-10 sum.
    #[test]
    fn top_domains_truncated_to_ten_with_ranks_and_percentages_of_domain_total() {
        let summary: Vec<DomainUsageSummary> = (0..12)
            .map(|i| domain_summary(1200 - i * 100, &format!("host{i}.com")))
            .collect();

        let entries = build_top_domains_from_summary(&summary);

        assert_eq!(entries.len(), 10);
        assert_eq!(
            entries.iter().map(|e| e.rank).collect::<Vec<_>>(),
            (1..=10).collect::<Vec<_>>()
        );
        assert_eq!(entries[0].domain, "host0.com");
        assert_eq!(entries[9].domain, "host9.com");
        assert_eq!(entries[0].total_millis, 1200);
        let expected_first = 1200.0 / 7800.0 * 100.0;
        assert!((entries[0].percentage - expected_first).abs() < 0.001);
        let expected_tenth = 300.0 / 7800.0 * 100.0;
        assert!((entries[9].percentage - expected_tenth).abs() < 0.001);
    }

    // Given an empty summary, and separately a zero-total summary
    // When domain slices and the top-domains list are built
    // Then both are empty.
    #[test]
    fn domain_builders_empty_or_zero_summary_return_empty() {
        assert!(build_domain_slices(&[]).is_empty());
        assert!(build_top_domains_from_summary(&[]).is_empty());

        let zero = vec![domain_summary(0, "zero.com")];
        assert!(build_domain_slices(&zero).is_empty());
        assert!(build_top_domains_from_summary(&zero).is_empty());
    }

    // Given a pre-sorted (total_millis DESC) summary of 20 apps
    // When app slices are built
    // Then there are 9 slices, "Other" equals the tail share of total
    // millis within 1e-9, and percentages sum to ~100.
    #[test]
    fn app_slices_presorted_tail_is_arithmetic_share() {
        let summary: Vec<AppUsageSummary> = (0..20)
            .map(|i| app_summary(((20 - i) * 100) as i64, &format!("app{i}")))
            .collect();
        let total: f64 = summary.iter().map(|s| s.total_millis as f64).sum();
        let tail: f64 = summary[8..].iter().map(|s| s.total_millis as f64).sum();

        let slices = build_app_slices(&summary, &[]);

        assert_eq!(slices.len(), 9);
        assert_eq!(slices[8].app_class, "Other");
        assert_eq!(slices[8].display_name, "Other");
        assert!((slices[8].percentage - tail / total * 100.0).abs() < 1e-9);
        let sum: f64 = slices.iter().map(|s| s.percentage).sum();
        assert!((sum - 100.0).abs() < 1e-9, "percentages sum to {sum}");
        assert_eq!(slices[0].app_class, "app0");
        assert_eq!(slices[7].app_class, "app7");
    }

    // Given 10 domains with equal totals, in input order
    // When domain slices are built
    // Then the first 8 keep input order (stable-sort tie behavior)
    // and the last two fold into "Other" at 20%.
    #[test]
    fn domain_slices_equal_totals_keep_input_order() {
        let summary: Vec<DomainUsageSummary> = (0..10)
            .map(|i| domain_summary(100, &format!("host{i}.com")))
            .collect();

        let slices = build_domain_slices(&summary);

        assert_eq!(slices.len(), 9);
        for (i, s) in slices[..8].iter().enumerate() {
            assert_eq!(s.app_class, format!("host{i}.com"));
        }
        assert!(slices[8].other);
        assert!((slices[8].percentage - 20.0).abs() < 1e-9);
    }

    // Given more category rows than the pie cap, pre-sorted DESC
    // When category slices are built (categories repeat: only 7 exist)
    // Then only the top 8 appear plus one aggregated "Other" slice and
    // percentages still sum to ~100.
    #[test]
    fn category_slices_cap_at_top_eight_plus_other() {
        let summary: Vec<CategoryUsageSummary> = (0..10)
            .map(|i| CategoryUsageSummary {
                category: Category::ALL[i % Category::ALL.len()],
                total_millis: ((10 - i) * 100) as i64,
            })
            .collect();

        let slices = build_category_slices(&summary, &Category::ALL);

        assert_eq!(slices.len(), 9);
        // Top slice is Productivity with its static hex color parsed.
        assert_eq!(slices[0].app_class, "Productivity");
        assert_eq!(
            slices[0].color_hsla,
            crate::theme::parse_hex(Category::Productivity.color())
        );
        assert_eq!(slices[8].display_name, "Other");
        assert!(slices[8].other);
        let sum: f64 = slices.iter().map(|s| s.percentage).sum();
        assert!((sum - 100.0).abs() < 0.001, "percentages sum to {sum}");
        let expected_other = (200.0 + 100.0) / 5500.0 * 100.0;
        assert!((slices[8].percentage - expected_other).abs() < 0.001);
        assert_eq!(slices[0].total_millis, 1000);
        assert_eq!(slices[8].total_millis, 200 + 100);
    }
}
