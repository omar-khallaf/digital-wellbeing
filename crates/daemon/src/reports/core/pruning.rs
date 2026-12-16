//! Periodic pruning of old events and daily-usage rows.

use std::time::Duration;

use chrono::Duration as ChronoDuration;
use wellbeing_core::Clock;

use crate::store::DbPool;

/// Periodic prune loop — runs every hour, deletes old events and daily_usage.
pub async fn prune_loop(pool: DbPool, clock: Box<dyn Clock>) {
    let mut interval = tokio::time::interval(Duration::from_secs(3600));
    interval.tick().await;

    loop {
        interval.tick().await;
        if let Err(e) = prune_cycle(&pool, &*clock).await {
            tracing::error!(error = %e, "prune cycle failed");
        }
    }
}

async fn prune_cycle(pool: &DbPool, clock: &dyn Clock) -> anyhow::Result<()> {
    let conn = pool.client().await?;
    let now = clock.now();
    let cutoff_millis = now.timestamp_millis() - 90 * 86400 * 1000;
    let cutoff_date = (now - ChronoDuration::days(90))
        .format("%Y-%m-%d")
        .to_string();

    // Delete old events in batches
    loop {
        let sql =
            "DELETE FROM events WHERE id IN (SELECT id FROM events WHERE timestamp < ?1 LIMIT ?2)";
        let result = conn.execute(sql, (cutoff_millis, 500)).await?;
        if result < 500 {
            break;
        }
    }

    // Delete old daily_usage_by_app rows in batches
    loop {
        let sql = "DELETE FROM daily_usage_by_app WHERE rowid IN (SELECT rowid FROM daily_usage_by_app WHERE date < ?1 LIMIT ?2)";
        let result = conn.execute(sql, (cutoff_date.as_str(), 500)).await?;
        if result < 500 {
            break;
        }
    }

    // Delete old daily_usage_by_title rows in batches
    loop {
        let sql = "DELETE FROM daily_usage_by_title WHERE rowid IN (SELECT rowid FROM daily_usage_by_title WHERE date < ?1 LIMIT ?2)";
        let result = conn.execute(sql, (cutoff_date.as_str(), 500)).await?;
        if result < 500 {
            break;
        }
    }

    // Delete old daily_usage_by_category rows in batches
    loop {
        let sql = "DELETE FROM daily_usage_by_category WHERE rowid IN (SELECT rowid FROM daily_usage_by_category WHERE date < ?1 LIMIT ?2)";
        let result = conn.execute(sql, (cutoff_date.as_str(), 500)).await?;
        if result < 500 {
            break;
        }
    }

    // Delete old daily_usage_by_domain rows in batches
    loop {
        let sql = "DELETE FROM daily_usage_by_domain WHERE rowid IN (SELECT rowid FROM daily_usage_by_domain WHERE date < ?1 LIMIT ?2)";
        let result = conn.execute(sql, (cutoff_date.as_str(), 500)).await?;
        if result < 500 {
            break;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::Duration as ChronoDuration;
    use tempfile::TempDir;
    use wellbeing_core::{Clock, SystemClock};

    use super::prune_cycle;
    use crate::store::{DbPool, StoreBuilder};

    async fn domain_row_exists(pool: &DbPool, date: &str, domain: &str) -> bool {
        let conn = pool.client().await.expect("client");
        let mut result = conn
            .query(
                "SELECT 1 FROM daily_usage_by_domain WHERE date = ?1 AND domain = ?2",
                (date, domain),
            )
            .await
            .expect("query domain row");
        result.next().await.expect("row").is_some()
    }

    #[tokio::test]
    async fn prune_cycle_deletes_domain_rows_older_than_90_days_and_keeps_recent_rows() {
        // Given a domain row older than the 90-day retention cutoff and a
        // row dated today.
        let tmp = TempDir::new().expect("temp dir");
        let pool = StoreBuilder::new(tmp.path().join("test.db"))
            .build()
            .await
            .expect("build store");
        let now = SystemClock.now();
        let old_date = (now - ChronoDuration::days(100))
            .format("%Y-%m-%d")
            .to_string();
        let today_date = now.format("%Y-%m-%d").to_string();
        let conn = pool.client().await.expect("client");
        for (date, domain) in [
            (old_date.as_str(), "old.example.com"),
            (today_date.as_str(), "recent.example.com"),
        ] {
            conn.execute(
                "INSERT INTO daily_usage_by_domain (date, user_id, domain, closed_millis, open_millis) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                (date, 1000_i64, domain, 1000_i64, 0_i64),
            )
            .await
            .expect("insert domain row");
        }

        // When running a prune cycle, Then the row older than 90 days is
        // deleted and today's row remains.
        prune_cycle(&pool, &SystemClock).await.expect("prune cycle");
        assert!(
            !domain_row_exists(&pool, &old_date, "old.example.com").await,
            "row dated {old_date} should be pruned"
        );
        assert!(
            domain_row_exists(&pool, &today_date, "recent.example.com").await,
            "row dated {today_date} should be kept"
        );
    }
}
