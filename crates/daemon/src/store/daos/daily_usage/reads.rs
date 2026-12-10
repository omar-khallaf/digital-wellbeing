//! Aggregated read queries for the daily_usage materialized tables.
//!
//! DAO functions only — return raw tuples via GROUP BY, no domain type
//! conversion.  Feature repositories map results to domain types.
//!
//! All queries are aggregate-only — per-row, per-date queries were removed
//! when the GUI switched to pre-aggregated summaries over D-Bus.

use wellbeing_core::Uid;

use crate::store::connection::DbConn;
use crate::store::schema_constants::{
    apps, daily_usage_by_app, daily_usage_by_category, daily_usage_by_domain, daily_usage_by_title,
};

/// (app_class, total_millis) — aggregated per-app total across a date range.
pub type AppSummaryRow = (String, i64);

/// (app_class, title, total_millis) — aggregated per-title total across a date range.
pub type TitleSummaryRow = (String, String, i64);

/// (domain, total_millis) — aggregated per-domain total across a date range.
pub type DomainSummaryRow = (String, i64);

/// Get today's total usage (closed + open) for a specific app.
pub(crate) async fn get_today_app_usage(
    conn: &DbConn,
    app_id: i32,
    uid: Uid,
    today: &str,
) -> anyhow::Result<i64> {
    let sql = format!(
        "SELECT {}, {} FROM {} WHERE {} = ?1 AND {} = ?2 AND {} = ?3",
        daily_usage_by_app::CLOSED_MILLIS,
        daily_usage_by_app::OPEN_MILLIS,
        daily_usage_by_app::TABLE,
        daily_usage_by_app::DATE,
        daily_usage_by_app::USER_ID,
        daily_usage_by_app::APP_ID,
    );

    let mut result = conn.query(&sql, (today, uid.0 as i32, app_id)).await?;
    if let Some(row) = result.next().await? {
        let closed: i64 = row.get(0)?;
        let open: i64 = row.get(1)?;
        Ok(closed + open)
    } else {
        Ok(0)
    }
}

/// Get today's total usage (closed + open) for a specific domain.
pub(crate) async fn get_today_domain_usage(
    conn: &DbConn,
    uid: Uid,
    domain: &str,
    today: &str,
) -> anyhow::Result<i64> {
    let sql = format!(
        "SELECT {}, {} FROM {} WHERE {} = ?1 AND {} = ?2 AND {} = ?3",
        daily_usage_by_domain::CLOSED_MILLIS,
        daily_usage_by_domain::OPEN_MILLIS,
        daily_usage_by_domain::TABLE,
        daily_usage_by_domain::DATE,
        daily_usage_by_domain::USER_ID,
        daily_usage_by_domain::DOMAIN,
    );

    let mut result = conn.query(&sql, (today, uid.0 as i32, domain)).await?;
    if let Some(row) = result.next().await? {
        let closed: i64 = row.get(0)?;
        let open: i64 = row.get(1)?;
        Ok(closed + open)
    } else {
        Ok(0)
    }
}

/// Get per-domain usage aggregated across a date range, sorted by total DESC.
pub(crate) async fn domain_usage_summary(
    conn: &DbConn,
    start_date: &str,
    end_date: &str,
    uid: u32,
) -> anyhow::Result<Vec<DomainSummaryRow>> {
    let sql = format!(
        "SELECT {}, SUM({}) as total \
         FROM {} \
         WHERE {} >= ?1 AND {} <= ?2 AND {} = ?3 \
         GROUP BY {} \
         ORDER BY total DESC",
        daily_usage_by_domain::DOMAIN,
        daily_usage_by_domain::TOTAL_MILLIS,
        daily_usage_by_domain::TABLE,
        daily_usage_by_domain::DATE,
        daily_usage_by_domain::DATE,
        daily_usage_by_domain::USER_ID,
        daily_usage_by_domain::DOMAIN,
    );

    let mut result = conn.query(&sql, (start_date, end_date, uid as i32)).await?;
    let mut rows = Vec::new();
    while let Some(row) = result.next().await? {
        rows.push((row.get(0)?, row.get(1)?));
    }
    Ok(rows)
}

/// Get per-app usage aggregated across a date range, sorted by total_millis DESC.
pub(crate) async fn app_usage_summary(
    conn: &DbConn,
    start_date: &str,
    end_date: &str,
    uid: u32,
) -> anyhow::Result<Vec<AppSummaryRow>> {
    let sql = format!(
        "SELECT a.{}, SUM(d.{}) as total \
         FROM {} d \
         INNER JOIN {} a ON a.{} = d.{} \
         WHERE d.{} >= ?1 AND d.{} <= ?2 AND d.{} = ?3 \
         GROUP BY a.{} \
         ORDER BY total DESC",
        apps::APP_CLASS,
        daily_usage_by_app::TOTAL_MILLIS,
        daily_usage_by_app::TABLE,
        apps::TABLE,
        apps::ID,
        daily_usage_by_app::APP_ID,
        daily_usage_by_app::DATE,
        daily_usage_by_app::DATE,
        daily_usage_by_app::USER_ID,
        apps::APP_CLASS,
    );

    let mut result = conn.query(&sql, (start_date, end_date, uid as i32)).await?;
    let mut rows = Vec::new();
    while let Some(row) = result.next().await? {
        rows.push((row.get(0)?, row.get(1)?));
    }
    Ok(rows)
}

/// Get per-title usage aggregated across a date range, sorted by total_millis DESC.
pub(crate) async fn title_usage_summary(
    conn: &DbConn,
    start_date: &str,
    end_date: &str,
    uid: u32,
) -> anyhow::Result<Vec<TitleSummaryRow>> {
    let sql = format!(
        "SELECT a.{}, d.{}, SUM(d.{}) as total \
         FROM {} d \
         INNER JOIN {} a ON a.{} = d.{} \
         WHERE d.{} >= ?1 AND d.{} <= ?2 AND d.{} = ?3 \
         GROUP BY a.{}, d.{} \
         ORDER BY total DESC",
        apps::APP_CLASS,
        daily_usage_by_title::TITLE,
        daily_usage_by_title::TOTAL_MILLIS,
        daily_usage_by_title::TABLE,
        apps::TABLE,
        apps::ID,
        daily_usage_by_title::APP_ID,
        daily_usage_by_title::DATE,
        daily_usage_by_title::DATE,
        daily_usage_by_title::USER_ID,
        apps::APP_CLASS,
        daily_usage_by_title::TITLE,
    );

    let mut result = conn.query(&sql, (start_date, end_date, uid as i32)).await?;
    let mut rows = Vec::new();
    while let Some(row) = result.next().await? {
        rows.push((row.get(0)?, row.get(1)?, row.get(2)?));
    }
    Ok(rows)
}

/// Get per-category usage aggregated across a date range, sorted by total_millis DESC.
/// Returns (category_discriminant, total_millis) — the category discriminant
/// is the `#[repr(u8)]` value of the [`Category`] enum (0=Productivity…6=Uncategorized).
pub(crate) async fn category_usage_summary(
    conn: &DbConn,
    start_date: &str,
    end_date: &str,
    uid: u32,
) -> anyhow::Result<Vec<(i32, i64)>> {
    let sql = format!(
        "SELECT d.{}, SUM(d.{}) as total \
         FROM {} d \
         WHERE d.{} >= ?1 AND d.{} <= ?2 AND d.{} = ?3 \
         GROUP BY d.{} \
         ORDER BY total DESC",
        daily_usage_by_category::CATEGORY,
        daily_usage_by_category::TOTAL_MILLIS,
        daily_usage_by_category::TABLE,
        daily_usage_by_category::DATE,
        daily_usage_by_category::DATE,
        daily_usage_by_category::USER_ID,
        daily_usage_by_category::CATEGORY,
    );

    let mut result = conn.query(&sql, (start_date, end_date, uid as i32)).await?;
    let mut rows = Vec::new();
    while let Some(row) = result.next().await? {
        rows.push((row.get(0)?, row.get(1)?));
    }
    Ok(rows)
}

/// Get total usage per date across a range, sorted by date ASC.
pub(crate) async fn daily_bar_totals(
    conn: &DbConn,
    start_date: &str,
    end_date: &str,
    uid: u32,
) -> anyhow::Result<Vec<(String, i64)>> {
    let sql = format!(
        "SELECT {}, SUM({}) as total \
         FROM {} \
         WHERE {} >= ?1 AND {} <= ?2 AND {} = ?3 \
         GROUP BY {} \
         ORDER BY {} ASC",
        daily_usage_by_app::DATE,
        daily_usage_by_app::TOTAL_MILLIS,
        daily_usage_by_app::TABLE,
        daily_usage_by_app::DATE,
        daily_usage_by_app::DATE,
        daily_usage_by_app::USER_ID,
        daily_usage_by_app::DATE,
        daily_usage_by_app::DATE,
    );

    let mut result = conn.query(&sql, (start_date, end_date, uid as i32)).await?;
    let mut rows = Vec::new();
    while let Some(row) = result.next().await? {
        rows.push((row.get(0)?, row.get(1)?));
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::store::StoreBuilder;
    use crate::store::daos::daily_usage::upserts::{ClosedDomainItem, batch_upsert_closed_domains};

    fn item(date: &str, uid: u32, domain: &str, delta_ms: i64) -> ClosedDomainItem {
        ClosedDomainItem {
            date: date.to_string(),
            uid: Uid(uid),
            domain: domain.to_string(),
            delta_ms,
        }
    }

    #[tokio::test]
    async fn domain_summary_aggregates_range_and_today_usage() {
        // Given closed domain rows across two days for two users.
        let tmp = TempDir::new().expect("temp dir");
        let pool = StoreBuilder::new(tmp.path().join("test.db"))
            .build()
            .await
            .expect("build store");
        let conn = pool.client().await.expect("client");
        batch_upsert_closed_domains(
            &conn,
            &[
                item("2026-01-01", 1000, "example.com", 60_000),
                item("2026-01-02", 1000, "example.com", 30_000),
                item("2026-01-02", 1000, "other.com", 10_000),
                item("2026-01-02", 1001, "example.com", 99_000),
            ],
        )
        .await
        .expect("batch upsert");

        // When summarizing uid 1000 over the range, Then totals aggregate
        // per domain, sorted DESC, excluding the other user's row.
        let rows = domain_usage_summary(&conn, "2026-01-01", "2026-01-02", 1000)
            .await
            .expect("summary");
        assert_eq!(
            rows,
            vec![
                ("example.com".to_string(), 90_000),
                ("other.com".to_string(), 10_000),
            ]
        );

        // Given the second day, When reading today's usage, Then only that
        // day's closed (+open) millis for the domain are returned.
        let today = get_today_domain_usage(&conn, Uid(1000), "example.com", "2026-01-02")
            .await
            .expect("today usage");
        assert_eq!(today, 30_000);
    }
}
