//! DashboardRepository — timeout-guarded D-Bus fetches with boundary validation.
//!
//! Each method wraps a zbus proxy call in `tokio::time::timeout` so a hung
//! connection never blocks the caller indefinitely.  Returns domain types
//! directly; the caller (viewmodel builder) never touches D-Bus.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::sync::RwLock;
use tokio::time::timeout;
use tracing::warn;
use wellbeing_core::*;

use crate::dbus::BusManager;
use crate::dbus::client::DaemonProxy;

const DBUS_TIMEOUT: Duration = Duration::from_secs(10);

/// Repository for dashboard D-Bus queries.
///
/// Owns a reference to `BusManager` for proxy creation.  All methods apply a
/// 10-second timeout — if D-Bus hangs the error propagates without blocking
/// the caller's task.
#[derive(Debug, Clone)]
pub struct DashboardRepo {
    pub(crate) bus: BusManager,
    /// Static-ish metadata (categories, app→category rows): fetched
    /// once per presence/policy generation instead of on every
    /// `fetch_all` (the per-minute `UsageUpdated` tick included).
    /// Shared across repo clones; cleared via
    /// [`Self::invalidate_static_cache`].
    static_cache: Arc<RwLock<DashboardStaticCache>>,
}

#[derive(Debug, Default)]
struct DashboardStaticCache {
    categories: Option<Vec<Category>>,
    app_categories: Option<Vec<AppCategoryRow>>,
}

/// Resolve a bridge-status fetch against the last-known value.
///
/// A successful fetch always wins; a failed fetch (D-Bus error or
/// timeout) preserves `previous_bridge_connected` so a transient
/// error cannot flip a healthy "Connected" to disconnected.
fn bridge_connected_or_last_known(result: Result<bool>, previous_bridge_connected: bool) -> bool {
    match result {
        Ok(connected) => connected,
        Err(e) => {
            warn!("dashboard: get_bridge_status failed: {e}");
            previous_bridge_connected
        }
    }
}

impl DashboardRepo {
    pub fn new(bus: BusManager) -> Self {
        Self {
            bus,
            static_cache: Arc::new(RwLock::new(DashboardStaticCache::default())),
        }
    }

    /// Drop cached static metadata so the next fetch re-reads it.
    /// Called on daemon (re)appearance and on `PolicyChanged` (the
    /// daemon emits it for category assignments too).
    pub async fn invalidate_static_cache(&self) {
        *self.static_cache.write().await = DashboardStaticCache::default();
    }

    async fn list_categories_cached(&self) -> Result<Vec<Category>> {
        let cached = self.static_cache.read().await.categories.clone();
        if let Some(categories) = cached {
            return Ok(categories);
        }
        let categories = self.list_categories().await?;
        self.static_cache.write().await.categories = Some(categories.clone());
        Ok(categories)
    }

    async fn get_app_categories_cached(&self) -> Result<Vec<AppCategoryRow>> {
        let cached = self.static_cache.read().await.app_categories.clone();
        if let Some(app_categories) = cached {
            return Ok(app_categories);
        }
        let app_categories = self.get_app_categories().await?;
        self.static_cache.write().await.app_categories = Some(app_categories.clone());
        Ok(app_categories)
    }

    /// Returns `Err` if the daemon is unreachable.
    pub(crate) async fn proxy(&self) -> Result<DaemonProxy<'static>> {
        self.bus.create_proxy().await
    }

    pub async fn get_blocked_apps(&self) -> Result<Vec<BlockedAppEntry>> {
        let proxy = self.proxy().await?;
        timeout(DBUS_TIMEOUT, proxy.get_blocked_apps())
            .await
            .map_err(|_| anyhow::anyhow!("timeout: get_blocked_apps"))?
            .map_err(Into::into)
    }

    pub async fn get_blocked_domains(&self) -> Result<Vec<BlockedDomainEntry>> {
        let proxy = self.proxy().await?;
        timeout(DBUS_TIMEOUT, proxy.get_blocked_domains())
            .await
            .map_err(|_| anyhow::anyhow!("timeout: get_blocked_domains"))?
            .map_err(Into::into)
    }

    /// Whether a browser bridge is registered for the calling uid.
    pub async fn get_bridge_status(&self) -> Result<bool> {
        let proxy = self.proxy().await?;
        timeout(DBUS_TIMEOUT, proxy.get_bridge_status())
            .await
            .map_err(|_| anyhow::anyhow!("timeout: get_bridge_status"))?
            .map_err(Into::into)
    }

    pub async fn get_day_events(&self, start_ms: i64, end_ms: i64) -> Result<Vec<DayEventRow>> {
        let proxy = self.proxy().await?;
        timeout(DBUS_TIMEOUT, proxy.get_day_events(start_ms, end_ms))
            .await
            .map_err(|_| anyhow::anyhow!("timeout: get_day_events"))?
            .map_err(Into::into)
    }

    /// Fetch the trailing pre-midnight seed: the last Focus strictly before
    /// `day_start_ms` with no close/Idle after it, trusted regardless of age.
    ///
    /// The daemon walks history backward in bounded batches (skipping
    /// measurement-ignored Resume rows) and returns at most one row.
    /// Returns `None` when history is empty or the latest meaningful row
    /// already ended the interval (Idle/close).
    pub async fn get_pre_midnight_seed(
        &self,
        day_start_ms: i64,
    ) -> Result<Option<(i64, AppClass)>> {
        let proxy = self.proxy().await?;
        let seed = timeout(DBUS_TIMEOUT, proxy.get_pre_midnight_seed(day_start_ms))
            .await
            .map_err(|_| anyhow::anyhow!("timeout: get_pre_midnight_seed"))??;
        Ok(seed.found.then_some((seed.timestamp, seed.app_class)))
    }

    pub async fn list_categories(&self) -> Result<Vec<Category>> {
        let proxy = self.proxy().await?;
        timeout(DBUS_TIMEOUT, proxy.list_categories())
            .await
            .map_err(|_| anyhow::anyhow!("timeout: list_categories"))?
            .map_err(Into::into)
    }

    pub async fn get_app_categories(&self) -> Result<Vec<AppCategoryRow>> {
        let proxy = self.proxy().await?;
        timeout(DBUS_TIMEOUT, proxy.get_app_categories())
            .await
            .map_err(|_| anyhow::anyhow!("timeout: get_app_categories"))?
            .map_err(Into::into)
    }

    /// Fetch pre-aggregated per-category totals across a date range,
    /// sorted by total_millis DESC from SQL.
    async fn get_category_usage_summary(
        &self,
        start: &str,
        end: &str,
    ) -> Result<Vec<CategoryUsageSummary>> {
        let proxy = self.proxy().await?;
        timeout(DBUS_TIMEOUT, proxy.get_category_usage_summary(start, end))
            .await
            .map_err(|_| anyhow::anyhow!("timeout: get_category_usage_summary"))?
            .map_err(Into::into)
    }

    /// Fetch all data needed to build a `DashboardViewModel`.
    ///
    /// Each D-Bus call has an independent 10s timeout so one hung call
    /// degrades gracefully — the caller sees a partial-error log and can
    /// decide to retry on the next tick.
    ///
    /// App/title/domain/category summary fields arrive pre-sorted by total_millis DESC
    /// (GROUP BY + ORDER BY in SQL via the generated `total_millis`
    /// column) — no GUI-side sorting or aggregation needed.
    pub async fn fetch_all(
        &self,
        range: DateRange,
        previous_bridge_connected: bool,
    ) -> Result<DashboardData> {
        let start = range.start_str();
        let end = range.end_str();

        let today = chrono::Utc::now().date_naive();
        let (day_start_ms, day_end_ms) = crate::dashboard::day_bounds_ms(today);

        let (
            blocks,
            blocked_domains,
            bridge,
            day_events,
            day_seed,
            cat_summary,
            cats,
            app_cats,
            app_sum,
            title_sum,
            domain_sum,
        ) = tokio::join!(
            self.get_blocked_apps(),
            self.get_blocked_domains(),
            self.get_bridge_status(),
            self.get_day_events(day_start_ms, day_end_ms),
            self.get_pre_midnight_seed(day_start_ms),
            self.get_category_usage_summary(&start, &end),
            self.list_categories_cached(),
            self.get_app_categories_cached(),
            self.get_app_usage_summary(&start, &end),
            self.get_title_usage_summary(&start, &end),
            self.get_domain_usage_range(&start, &end),
        );

        Ok(DashboardData {
            blocked: blocks.unwrap_or_else(|e| {
                warn!("dashboard: get_blocked_apps failed: {e}");
                vec![]
            }),
            blocked_domains: blocked_domains.unwrap_or_else(|e| {
                warn!("dashboard: get_blocked_domains failed: {e}");
                vec![]
            }),
            bridge_connected: bridge_connected_or_last_known(bridge, previous_bridge_connected),
            day_events: day_events.unwrap_or_else(|e| {
                warn!("dashboard: get_day_events failed: {e}");
                vec![]
            }),
            day_seed: day_seed.unwrap_or_else(|e| {
                warn!("dashboard: get_pre_midnight_seed failed: {e}");
                None
            }),
            category_summary: cat_summary.unwrap_or_else(|e| {
                warn!("dashboard: get_category_usage_summary failed: {e}");
                vec![]
            }),
            categories: cats.unwrap_or_else(|e| {
                warn!("dashboard: list_categories failed: {e}");
                vec![]
            }),
            app_categories: app_cats.unwrap_or_else(|e| {
                warn!("dashboard: get_app_categories failed: {e}");
                vec![]
            }),
            app_summary: app_sum.unwrap_or_else(|e| {
                warn!("dashboard: get_app_usage_summary failed: {e}");
                vec![]
            }),
            title_summary: title_sum.unwrap_or_else(|e| {
                warn!("dashboard: get_title_usage_summary failed: {e}");
                vec![]
            }),
            domain_summary: domain_sum.unwrap_or_else(|e| {
                warn!("dashboard: get_domain_usage_range failed: {e}");
                vec![]
            }),
        })
    }

    /// Fetch only the data a `UsageUpdated` tick can have changed:
    /// today's summaries + day events/seed. Blocked lists, static
    /// metadata, and bridge status are left to their own targeted
    /// handlers / cache — bridge transitions arrive via the
    /// `BridgeStatusChanged` signal (full fetches and the flow's
    /// subscription heal read the truth), so the per-minute tick
    /// costs 6 calls instead of a full fetch and never races the
    /// signal patch with a second writer. Per-field degradation
    /// mirrors `fetch_all`.
    pub async fn fetch_usage(&self, range: DateRange) -> DashboardUsage {
        let start = range.start_str();
        let end = range.end_str();
        let today = chrono::Utc::now().date_naive();
        let (day_start_ms, day_end_ms) = crate::dashboard::day_bounds_ms(today);

        let (day_events, day_seed, cat_summary, app_sum, title_sum, domain_sum) = tokio::join!(
            self.get_day_events(day_start_ms, day_end_ms),
            self.get_pre_midnight_seed(day_start_ms),
            self.get_category_usage_summary(&start, &end),
            self.get_app_usage_summary(&start, &end),
            self.get_title_usage_summary(&start, &end),
            self.get_domain_usage_range(&start, &end),
        );

        DashboardUsage {
            day_events: day_events.unwrap_or_else(|e| {
                warn!("dashboard: get_day_events failed: {e}");
                vec![]
            }),
            day_seed: day_seed.unwrap_or_else(|e| {
                warn!("dashboard: get_pre_midnight_seed failed: {e}");
                None
            }),
            category_summary: cat_summary.unwrap_or_else(|e| {
                warn!("dashboard: get_category_usage_summary failed: {e}");
                vec![]
            }),
            app_summary: app_sum.unwrap_or_else(|e| {
                warn!("dashboard: get_app_usage_summary failed: {e}");
                vec![]
            }),
            title_summary: title_sum.unwrap_or_else(|e| {
                warn!("dashboard: get_title_usage_summary failed: {e}");
                vec![]
            }),
            domain_summary: domain_sum.unwrap_or_else(|e| {
                warn!("dashboard: get_domain_usage_range failed: {e}");
                vec![]
            }),
        }
    }

    /// Fetch aggregated per-app totals across a date range, sorted by total_millis DESC.
    async fn get_app_usage_summary(&self, start: &str, end: &str) -> Result<Vec<AppUsageSummary>> {
        let proxy = self.proxy().await?;
        timeout(DBUS_TIMEOUT, proxy.get_app_usage_summary(start, end))
            .await
            .map_err(|_| anyhow::anyhow!("timeout: get_app_usage_summary"))?
            .map_err(Into::into)
    }

    /// Fetch aggregated per-title totals across a date range, sorted by total_millis DESC.
    async fn get_title_usage_summary(
        &self,
        start: &str,
        end: &str,
    ) -> Result<Vec<TitleUsageSummary>> {
        let proxy = self.proxy().await?;
        timeout(DBUS_TIMEOUT, proxy.get_title_usage_summary(start, end))
            .await
            .map_err(|_| anyhow::anyhow!("timeout: get_title_usage_summary"))?
            .map_err(Into::into)
    }

    /// Fetch aggregated per-domain totals across a date range, sorted by total_millis DESC.
    async fn get_domain_usage_range(
        &self,
        start: &str,
        end: &str,
    ) -> Result<Vec<DomainUsageSummary>> {
        let proxy = self.proxy().await?;
        timeout(DBUS_TIMEOUT, proxy.get_domain_usage_range(start, end))
            .await
            .map_err(|_| anyhow::anyhow!("timeout: get_domain_usage_range"))?
            .map_err(Into::into)
    }
}

/// Raw D-Bus response bundle for the dashboard screen.
#[derive(Debug, Clone, PartialEq)]
pub struct DashboardData {
    pub blocked: Vec<BlockedAppEntry>,
    pub blocked_domains: Vec<BlockedDomainEntry>,
    /// Bridge registered for the calling uid at fetch time.
    pub bridge_connected: bool,
    pub day_events: Vec<DayEventRow>,
    /// Trailing pre-midnight seed: last pre-midnight Focus `(timestamp, app)`
    /// with no close/Idle after it, or `None` when the interval already ended.
    pub day_seed: Option<(i64, AppClass)>,
    /// Pre-aggregated per-category totals, sorted by total_millis DESC from SQL.
    pub category_summary: Vec<CategoryUsageSummary>,
    pub categories: Vec<Category>,
    pub app_categories: Vec<AppCategoryRow>,
    /// Pre-aggregated per-app totals, sorted by total_millis DESC from SQL.
    pub app_summary: Vec<AppUsageSummary>,
    /// Pre-aggregated per-title totals, sorted by total_millis DESC from SQL.
    pub title_summary: Vec<TitleUsageSummary>,
    /// Pre-aggregated per-domain totals, sorted by total_millis DESC from SQL.
    pub domain_summary: Vec<DomainUsageSummary>,
}

/// Usage-only bundle for the targeted `UsageUpdated` patch (see
/// [`DashboardRepo::fetch_usage`]); patched into
/// `DashboardData` fields of the same names.
#[derive(Debug, Clone, PartialEq)]
pub struct DashboardUsage {
    pub day_events: Vec<DayEventRow>,
    pub day_seed: Option<(i64, AppClass)>,
    pub category_summary: Vec<CategoryUsageSummary>,
    pub app_summary: Vec<AppUsageSummary>,
    pub title_summary: Vec<TitleUsageSummary>,
    pub domain_summary: Vec<DomainUsageSummary>,
}

#[cfg(test)]
mod tests {
    use super::bridge_connected_or_last_known;

    // Given a successful bridge-status fetch
    // When the result is resolved against the last-known value
    // Then the fetched value wins in both directions.
    #[test]
    fn bridge_status_success_always_wins() {
        assert!(bridge_connected_or_last_known(Ok(true), false));
        assert!(!bridge_connected_or_last_known(Ok(false), true));
    }

    // Given a failed bridge-status fetch (D-Bus error or timeout)
    // When the result is resolved against the last-known value
    // Then the last-known value is preserved (initial false stays false).
    #[test]
    fn bridge_status_error_preserves_last_known() {
        let err = || Err(anyhow::anyhow!("timeout: get_bridge_status"));
        assert!(bridge_connected_or_last_known(err(), true));
        assert!(!bridge_connected_or_last_known(err(), false));
    }
}
