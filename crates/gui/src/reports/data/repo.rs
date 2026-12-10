//! ReportsRepository — timeout-guarded D-Bus fetches with boundary validation.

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

/// Repository for reports screen D-Bus queries.
#[derive(Debug, Clone)]
pub struct ReportsRepo {
    pub(crate) bus: BusManager,
    /// App→category rows are static-ish metadata: cached across
    /// fetches (shared across repo clones) and cleared via
    /// [`Self::invalidate_static_cache`] on daemon (re)appearance /
    /// `PolicyChanged`, instead of refetching on every tick.
    app_categories_cache: Arc<RwLock<Option<Vec<AppCategoryRow>>>>,
}

impl ReportsRepo {
    pub fn new(bus: BusManager) -> Self {
        Self {
            bus,
            app_categories_cache: Arc::new(RwLock::new(None)),
        }
    }

    /// Drop the cached app→category rows so the next fetch re-reads them.
    pub async fn invalidate_static_cache(&self) {
        *self.app_categories_cache.write().await = None;
    }

    async fn get_app_categories_cached(&self) -> Result<Vec<AppCategoryRow>> {
        let cached = self.app_categories_cache.read().await.clone();
        if let Some(app_categories) = cached {
            return Ok(app_categories);
        }
        let app_categories = self.get_app_categories().await?;
        *self.app_categories_cache.write().await = Some(app_categories.clone());
        Ok(app_categories)
    }

    pub(crate) async fn proxy(&self) -> Result<DaemonProxy<'static>> {
        self.bus.create_proxy().await
    }

    /// Fetch per-date total usage across a range, pre-aggregated by SQL.
    pub async fn get_daily_bar_totals(&self, start: &str, end: &str) -> Result<Vec<DateTotal>> {
        let proxy = self.proxy().await?;
        timeout(DBUS_TIMEOUT, proxy.get_daily_bar_totals(start, end))
            .await
            .map_err(|_| anyhow::anyhow!("timeout: get_daily_bar_totals"))?
            .map_err(Into::into)
    }

    pub async fn get_app_categories(&self) -> Result<Vec<AppCategoryRow>> {
        let proxy = self.proxy().await?;
        timeout(DBUS_TIMEOUT, proxy.get_app_categories())
            .await
            .map_err(|_| anyhow::anyhow!("timeout: get_app_categories"))?
            .map_err(Into::into)
    }

    /// Fetch aggregated per-app totals across a date range, sorted by total_millis DESC.
    pub async fn get_app_usage_summary(
        &self,
        start: &str,
        end: &str,
    ) -> Result<Vec<AppUsageSummary>> {
        let proxy = self.proxy().await?;
        timeout(DBUS_TIMEOUT, proxy.get_app_usage_summary(start, end))
            .await
            .map_err(|_| anyhow::anyhow!("timeout: get_app_usage_summary"))?
            .map_err(Into::into)
    }

    /// Fetch aggregated per-domain totals across a date range, sorted by total_millis DESC.
    pub async fn get_domain_usage_range(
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

    pub async fn get_day_events(&self, start_ms: i64, end_ms: i64) -> Result<Vec<DayEventRow>> {
        let proxy = self.proxy().await?;
        timeout(DBUS_TIMEOUT, proxy.get_day_events(start_ms, end_ms))
            .await
            .map_err(|_| anyhow::anyhow!("timeout: get_day_events"))?
            .map_err(Into::into)
    }

    /// Fetch the trailing pre-range seed: the last Focus strictly before
    /// `range_start_ms` with no close/Idle after it (mirrors
    /// `DashboardRepo::get_pre_midnight_seed`). The daemon resolves it
    /// walking backward in bounded batches — one row over D-Bus.
    pub async fn get_pre_range_seed(&self, range_start_ms: i64) -> Result<Option<(i64, AppClass)>> {
        let proxy = self.proxy().await?;
        let seed = timeout(DBUS_TIMEOUT, proxy.get_pre_midnight_seed(range_start_ms))
            .await
            .map_err(|_| anyhow::anyhow!("timeout: get_pre_midnight_seed"))??;
        Ok(seed.found.then_some((seed.timestamp, seed.app_class)))
    }

    /// Fetch aggregated per-title totals across a date range, sorted by total_millis DESC.
    pub async fn get_title_usage_summary(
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

    /// Fetch all data needed for the reports screen.
    ///
    /// All summary fields (app, title, daily bar) arrive pre-aggregated by
    /// SQL — no GUI-side sorting or flattening needed.
    pub async fn fetch_all(&self, range: DateRange) -> Result<ReportsData> {
        let start = range.start_str();
        let end = range.end_str();

        let range_start_ms = crate::dashboard::day_bounds_ms(range.start).0;
        let range_end_ms = crate::dashboard::day_bounds_ms(range.end).1;

        let (
            daily_totals,
            app_cats,
            app_summary,
            title_summary,
            domain_summary,
            day_events,
            day_seed,
        ) = tokio::join!(
            self.get_daily_bar_totals(&start, &end),
            self.get_app_categories_cached(),
            self.get_app_usage_summary(&start, &end),
            self.get_title_usage_summary(&start, &end),
            self.get_domain_usage_range(&start, &end),
            self.get_day_events(range_start_ms, range_end_ms),
            self.get_pre_range_seed(range_start_ms),
        );

        Ok(ReportsData {
            daily_totals: daily_totals.unwrap_or_else(|e| {
                warn!("reports: get_daily_bar_totals failed: {e}");
                vec![]
            }),
            app_categories: app_cats.unwrap_or_else(|e| {
                warn!("reports: get_app_categories failed: {e}");
                vec![]
            }),
            app_summary: app_summary.unwrap_or_else(|e| {
                warn!("reports: get_app_usage_summary failed: {e}");
                vec![]
            }),
            title_summary: title_summary.unwrap_or_else(|e| {
                warn!("reports: get_title_usage_summary failed: {e}");
                vec![]
            }),
            domain_summary: domain_summary.unwrap_or_else(|e| {
                warn!("reports: get_domain_usage_range failed: {e}");
                vec![]
            }),
            day_events: day_events.unwrap_or_else(|e| {
                warn!("reports: get_day_events failed: {e}");
                vec![]
            }),
            day_seed: day_seed.unwrap_or_else(|e| {
                warn!("reports: get_pre_range_seed failed: {e}");
                None
            }),
        })
    }
}

/// Raw D-Bus response bundle for the reports screen.
#[derive(Debug, Clone, PartialEq)]
pub struct ReportsData {
    /// Per-date total usage for the bar chart, pre-aggregated by SQL.
    pub daily_totals: Vec<DateTotal>,
    pub app_categories: Vec<AppCategoryRow>,
    /// Pre-aggregated per-app totals, sorted by total_millis DESC from SQL.
    pub app_summary: Vec<AppUsageSummary>,
    /// Pre-aggregated per-title totals, sorted by total_millis DESC from SQL.
    pub title_summary: Vec<TitleUsageSummary>,
    /// Pre-aggregated per-domain totals, sorted by total_millis DESC from SQL.
    pub domain_summary: Vec<DomainUsageSummary>,
    /// Raw day events across the whole range, split per day by the VM.
    pub day_events: Vec<DayEventRow>,
    /// Trailing pre-range seed (last open Focus before the range).
    pub day_seed: Option<(i64, AppClass)>,
}
