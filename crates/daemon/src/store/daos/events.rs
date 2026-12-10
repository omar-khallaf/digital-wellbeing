//! Event repository — the `events` table.
//!
//! The events table is append-only. Uses raw SQL via turso.

use std::collections::HashMap;

use turso::{Value, params_from_iter};
use wellbeing_core::{AppClass, DayEventRow, EventType, PreMidnightSeed, Uid, WindowTitle};

use crate::blocking::domain::TimedEvent;
use crate::store::connection::DbConn;
use crate::store::schema_constants::events;

/// Event row type (plain struct, no diesel derives).
#[derive(Debug, Clone)]
pub struct EventRow {
    pub id: i32,
    pub event_type: i32,
    pub user_id: i32,
    pub timestamp: i64,
    pub app_class: Option<String>,
    pub title: Option<String>,
}

/// Rows fetched per backward batch when resolving the pre-midnight seed.
/// Only Resume rows continue the scan past one batch, so typical lookups
/// read a single batch.
const PRE_MIDNIGHT_SEED_BATCH_SIZE: i64 = 64;

/// Stored app class as a validated [`AppClass`]; NULL/empty/invalid stored
/// values surface as `"unknown"` (the sentinel `get_day_events` uses).
fn app_class_or_unknown(app_class: Option<String>) -> AppClass {
    app_class
        .filter(|s| !s.is_empty())
        .and_then(|s| AppClass::new(&s).ok())
        .unwrap_or_else(|| AppClass::new("unknown").unwrap())
}

pub(crate) struct EventDao;

impl EventDao {
    /// Insert all events in a single multi-row INSERT statement.
    /// Replaces N individual INSERTs with one round-trip.
    pub(crate) async fn batch_insert_events(
        conn: &DbConn,
        events: &[TimedEvent],
    ) -> anyhow::Result<()> {
        if events.is_empty() {
            return Ok(());
        }

        let n = events.len();
        let cols = format!(
            "{}, {}, {}, {}, {}",
            events::EVENT_TYPE,
            events::USER_ID,
            events::TIMESTAMP,
            events::APP_CLASS,
            events::TITLE,
        );

        // Build VALUES (?, ?, ?, ?, ?), ..., (?, ?, ?, ?, ?) for N rows
        let row_placeholder = "(?, ?, ?, ?, ?)";
        let mut values = String::with_capacity(n * (row_placeholder.len() + 2));
        for i in 0..n {
            if i > 0 {
                values.push_str(", ");
            }
            values.push_str(row_placeholder);
        }

        let sql = format!("INSERT INTO {} ({}) VALUES {}", events::TABLE, cols, values,);

        let mut params: Vec<Value> = Vec::with_capacity(n * 5);
        for timed in events {
            let event = &timed.event;
            params.push(i32::from(event.event_type()).into());
            params.push((event.uid().0 as i32).into());
            params.push(timed.timestamp.timestamp_millis().into());
            // SQLite TEXT columns accept empty string for NULL app_class/title
            params.push(
                event
                    .app_class()
                    .map(|s| Value::Text(s.as_ref().to_string()))
                    .unwrap_or(Value::Null),
            );
            params.push(
                event
                    .title()
                    .map(|t| Value::Text(t.as_str().to_string()))
                    .unwrap_or(Value::Null),
            );
        }

        conn.execute(&sql, params_from_iter(params)).await?;
        Ok(())
    }

    pub(crate) async fn get_day_events(
        conn: &DbConn,
        uid: i32,
        start_millis: i64,
        end_millis: i64,
    ) -> anyhow::Result<Vec<DayEventRow>> {
        let sql = format!(
            "SELECT {}, {}, {}, {}, {}, {} FROM {} WHERE {} = ?1 AND {} >= ?2 AND {} < ?3 ORDER BY {} ASC",
            events::ID,
            events::EVENT_TYPE,
            events::USER_ID,
            events::TIMESTAMP,
            events::APP_CLASS,
            events::TITLE,
            events::TABLE,
            events::USER_ID,
            events::TIMESTAMP,
            events::TIMESTAMP,
            events::TIMESTAMP,
        );

        let mut result = conn.query(&sql, (uid, start_millis, end_millis)).await?;
        let mut rows = Vec::new();

        while let Some(row) = result.next().await? {
            rows.push(EventRow {
                id: row.get(0)?,
                event_type: row.get(1)?,
                user_id: row.get(2)?,
                timestamp: row.get(3)?,
                app_class: row.get(4)?,
                title: row.get(5)?,
            });
        }

        Ok(rows
            .into_iter()
            .map(|row| DayEventRow {
                id: row.id as u64,
                event_type: EventType::try_from(row.event_type).unwrap_or(EventType::Focus),
                timestamp: row.timestamp,
                app_class: app_class_or_unknown(row.app_class),
                title: WindowTitle::new(&row.title.unwrap_or_default()),
                user_id: row.user_id as u64,
            })
            .collect())
    }

    /// Backward seed-batch SQL: rows strictly before the bound and
    /// strictly older than the keyset cursor, newest first.
    fn seed_batch_sql() -> String {
        format!(
            "SELECT {}, {}, {}, {} FROM {} WHERE {} = ?1 AND {} < ?2 \
             AND ({} < ?3 OR ({} = ?3 AND {} < ?4)) \
             ORDER BY {} DESC, {} DESC LIMIT ?5",
            events::ID,
            events::EVENT_TYPE,
            events::TIMESTAMP,
            events::APP_CLASS,
            events::TABLE,
            events::USER_ID,
            events::TIMESTAMP,
            events::TIMESTAMP,
            events::TIMESTAMP,
            events::ID,
            events::TIMESTAMP,
            events::ID,
        )
    }

    /// One backward batch of `(id, event_type, timestamp, app_class)` rows
    /// strictly before `before_millis` and strictly older than the
    /// `(cursor_timestamp, cursor_id)` keyset position, newest first.
    async fn query_seed_batch(
        conn: &DbConn,
        uid: i32,
        before_millis: i64,
        cursor: (i64, i64),
    ) -> anyhow::Result<Vec<EventRow>> {
        let params = params_from_iter(vec![
            Value::from(uid),
            Value::from(before_millis),
            Value::from(cursor.0),
            Value::from(cursor.1),
            Value::from(PRE_MIDNIGHT_SEED_BATCH_SIZE),
        ]);
        let mut result = conn.query(&Self::seed_batch_sql(), params).await?;
        let mut rows = Vec::with_capacity(PRE_MIDNIGHT_SEED_BATCH_SIZE as usize);
        while let Some(row) = result.next().await? {
            rows.push(EventRow {
                id: row.get(0)?,
                event_type: row.get(1)?,
                user_id: uid,
                timestamp: row.get(2)?,
                app_class: row.get(3)?,
                title: None,
            });
        }
        Ok(rows)
    }

    /// Trailing open focus strictly before `before_millis` for `uid`:
    /// walking newest-first, Resume rows are skipped, the first Focus is
    /// the seed, and the first close event (Unfocus/Idle/…) ends the
    /// interval with no seed. History is scanned in bounded batches —
    /// only leading Resume runs continue past the first batch.
    pub(crate) async fn get_pre_midnight_seed(
        conn: &DbConn,
        uid: i32,
        before_millis: i64,
    ) -> anyhow::Result<PreMidnightSeed> {
        let mut cursor = (i64::MAX, i64::MAX);
        loop {
            let rows = Self::query_seed_batch(conn, uid, before_millis, cursor).await?;
            let Some(last) = rows.last() else {
                return Ok(PreMidnightSeed::absent());
            };
            for row in &rows {
                match EventType::try_from(row.event_type).unwrap_or(EventType::Focus) {
                    EventType::Resume => {}
                    EventType::Focus => {
                        return Ok(PreMidnightSeed::seed(
                            row.timestamp,
                            app_class_or_unknown(row.app_class.clone()),
                        ));
                    }
                    EventType::Unfocus
                    | EventType::Idle
                    | EventType::Suspend
                    | EventType::ShutDown
                    | EventType::Locked
                    | EventType::LoggedOut
                    | EventType::Block => return Ok(PreMidnightSeed::absent()),
                }
            }
            cursor = (last.timestamp, i64::from(last.id));
        }
    }

    pub(crate) async fn get_last_events_for_uids(
        conn: &DbConn,
        uids: &[Uid],
    ) -> anyhow::Result<HashMap<Uid, Option<EventRow>>> {
        let mut results: HashMap<Uid, Option<EventRow>> =
            uids.iter().map(|&uid| (uid, None)).collect();

        if uids.is_empty() {
            return Ok(results);
        }

        let raw_uids: Vec<i32> = uids.iter().map(|uid| uid.0 as i32).collect();
        let uid_placeholders: Vec<String> = raw_uids.iter().map(|_| "?".to_string()).collect();
        let uid_list = uid_placeholders.join(", ");

        let ignored_types: Vec<i32> = EventType::IGNORED_BY_MEASUREMENT
            .iter()
            .map(|&et| et.into())
            .collect();
        let ignored_placeholders: Vec<String> =
            ignored_types.iter().map(|_| "?".to_string()).collect();
        let ignored_list = ignored_placeholders.join(", ");

        // Find the latest non-ignored event per user using MAX(timestamp).
        // The composite index idx_events_user_type_ts_id
        // (user_id, event_type, timestamp, id) allows SQLite to resolve
        // this as a group-wise index scan — one seek per user to the
        // last entry (by timestamp) that isn't Idle/Resume.
        let sql = format!(
            "SELECT e.{}, e.{}, e.{}, e.{}, e.{}, e.{} FROM {} e \
             WHERE (e.{} , e.{}) IN ( \
                 SELECT e2.{} , MAX(e2.{}) \
                 FROM {} e2 \
                 WHERE e2.{} IN ({}) \
                 AND e2.{} NOT IN ({}) \
                 GROUP BY e2.{} \
             )",
            events::ID,
            events::EVENT_TYPE,
            events::USER_ID,
            events::TIMESTAMP,
            events::APP_CLASS,
            events::TITLE,
            events::TABLE,
            events::USER_ID,
            events::TIMESTAMP,
            events::USER_ID,
            events::TIMESTAMP,
            events::TABLE,
            events::USER_ID,
            uid_list,
            events::EVENT_TYPE,
            ignored_list,
            events::USER_ID,
        );

        let mut params: Vec<i32> = raw_uids;
        params.extend(ignored_types);

        match conn.query(&sql, params_from_iter(params)).await {
            Ok(mut result) => {
                while let Some(row) = result.next().await? {
                    let user_id: i32 = row.get(2)?;
                    let uid = Uid(user_id as u32);
                    results.insert(
                        uid,
                        Some(EventRow {
                            id: row.get(0)?,
                            event_type: row.get(1)?,
                            user_id,
                            timestamp: row.get(3)?,
                            app_class: row.get(4)?,
                            title: row.get(5)?,
                        }),
                    );
                }
            }
            Err(e) => {
                return Err(anyhow::anyhow!("query failed: {}", e));
            }
        }

        Ok(results)
    }

    pub(crate) async fn get_uids_with_open_intervals(conn: &DbConn) -> anyhow::Result<Vec<Uid>> {
        // Discriminants derived from the enum (not hardcoded):
        // Focus = 0 opens an interval; IGNORED_BY_MEASUREMENT = (Idle = 2, Resume = 3).
        let focus: i32 = EventType::Focus.into();
        let ignored: Vec<i32> = EventType::IGNORED_BY_MEASUREMENT
            .iter()
            .map(|&et| i32::from(et))
            .collect();
        let sql = format!(
            "SELECT {} FROM (SELECT {}, {}, ROW_NUMBER() OVER (PARTITION BY {} ORDER BY {} DESC, {} DESC) AS rn FROM {} WHERE {} NOT IN ({})) WHERE rn = 1 AND {} = {}",
            events::USER_ID,
            events::USER_ID,
            events::EVENT_TYPE,
            events::USER_ID,
            events::TIMESTAMP,
            events::ID,
            events::TABLE,
            events::EVENT_TYPE,
            ignored
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join(", "),
            events::EVENT_TYPE,
            focus,
        );
        let mut result = conn.query(&sql, ()).await?;
        let mut uids = Vec::new();
        while let Some(row) = result.next().await? {
            let user_id: i32 = row.get(0)?;
            uids.push(Uid(user_id as u32));
        }
        Ok(uids)
    }

    pub(crate) async fn get_event_range(
        conn: &DbConn,
        start: i64,
        end: i64,
    ) -> anyhow::Result<Vec<EventRow>> {
        let sql = format!(
            "SELECT {}, {}, {}, {}, {}, {} FROM {} WHERE {} >= ?1 AND {} <= ?2 ORDER BY {} ASC",
            events::ID,
            events::EVENT_TYPE,
            events::USER_ID,
            events::TIMESTAMP,
            events::APP_CLASS,
            events::TITLE,
            events::TABLE,
            events::TIMESTAMP,
            events::TIMESTAMP,
            events::TIMESTAMP,
        );

        let mut result = conn.query(&sql, (start, end)).await?;
        let mut rows = Vec::new();

        while let Some(row) = result.next().await? {
            rows.push(EventRow {
                id: row.get(0)?,
                event_type: row.get(1)?,
                user_id: row.get(2)?,
                timestamp: row.get(3)?,
                app_class: row.get(4)?,
                title: row.get(5)?,
            });
        }

        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;
    use turso::{Value, params_from_iter};
    use wellbeing_core::{AppClass, EventType, PreMidnightSeed};

    use super::*;
    use crate::store::{DbPool, StoreBuilder};

    async fn setup_conn() -> (TempDir, DbPool, DbConn) {
        let tmp = TempDir::new().expect("temp dir");
        let pool = StoreBuilder::new(tmp.path().join("test.db"))
            .build()
            .await
            .expect("build store");
        let conn = pool.client().await.expect("client");
        (tmp, pool, conn)
    }

    async fn insert_event(
        conn: &DbConn,
        uid: i32,
        event_type: EventType,
        timestamp: i64,
        app_class: &str,
    ) {
        let sql = format!(
            "INSERT INTO {} ({}, {}, {}, {}, {}) VALUES (?, ?, ?, ?, ?)",
            events::TABLE,
            events::EVENT_TYPE,
            events::USER_ID,
            events::TIMESTAMP,
            events::APP_CLASS,
            events::TITLE,
        );
        // Schema CHECK: Focus/Block rows carry app_class+title; all other
        // types store NULLs (mirrors batch_insert_events).
        let (app_value, title_value) = if matches!(event_type, EventType::Focus | EventType::Block)
        {
            (
                Value::Text(app_class.to_string()),
                Value::Text(String::new()),
            )
        } else {
            (Value::Null, Value::Null)
        };
        let params: Vec<Value> = vec![
            i32::from(event_type).into(),
            uid.into(),
            timestamp.into(),
            app_value,
            title_value,
        ];
        conn.execute(&sql, params_from_iter(params))
            .await
            .expect("insert event");
    }

    /// Given a lone open Focus before the bound, when the seed is queried,
    /// then it returns that Focus.
    #[tokio::test]
    async fn open_focus_before_bound_returns_seed() {
        let (_tmp, _pool, conn) = setup_conn().await;
        insert_event(&conn, 1000, EventType::Focus, 1000, "org.mozilla.Firefox").await;

        let seed = EventDao::get_pre_midnight_seed(&conn, 1000, 2000)
            .await
            .expect("seed query");

        assert_eq!(
            seed,
            PreMidnightSeed::seed(
                1000,
                AppClass::new("org.mozilla.Firefox").expect("valid app class")
            )
        );
    }

    /// Given Focus followed by Unfocus, when the seed is queried, then the
    /// interval is closed and no seed is returned.
    #[tokio::test]
    async fn closed_interval_returns_absent() {
        let (_tmp, _pool, conn) = setup_conn().await;
        insert_event(&conn, 1000, EventType::Focus, 1000, "org.mozilla.Firefox").await;
        insert_event(&conn, 1000, EventType::Unfocus, 1500, "org.mozilla.Firefox").await;

        let seed = EventDao::get_pre_midnight_seed(&conn, 1000, 2000)
            .await
            .expect("seed query");

        assert_eq!(seed, PreMidnightSeed::absent());
    }

    /// Given Focus followed by Idle, when the seed is queried, then the
    /// interval is closed and no seed is returned.
    #[tokio::test]
    async fn idle_after_focus_returns_absent() {
        let (_tmp, _pool, conn) = setup_conn().await;
        insert_event(&conn, 1000, EventType::Focus, 1000, "org.mozilla.Firefox").await;
        insert_event(&conn, 1000, EventType::Idle, 1500, "org.mozilla.Firefox").await;

        let seed = EventDao::get_pre_midnight_seed(&conn, 1000, 2000)
            .await
            .expect("seed query");

        assert_eq!(seed, PreMidnightSeed::absent());
    }

    /// Given Resume rows after an open Focus, when the seed is queried,
    /// then Resumes are skipped and the Focus is returned.
    #[tokio::test]
    async fn resume_rows_are_skipped() {
        let (_tmp, _pool, conn) = setup_conn().await;
        insert_event(&conn, 1000, EventType::Focus, 1000, "org.mozilla.Firefox").await;
        insert_event(&conn, 1000, EventType::Resume, 1500, "org.mozilla.Firefox").await;
        insert_event(&conn, 1000, EventType::Resume, 1800, "org.mozilla.Firefox").await;

        let seed = EventDao::get_pre_midnight_seed(&conn, 1000, 2000)
            .await
            .expect("seed query");

        assert!(seed.found);
        assert_eq!(seed.timestamp, 1000);
    }

    /// Given only Resume rows, when the seed is queried, then no seed.
    #[tokio::test]
    async fn resume_only_history_returns_absent() {
        let (_tmp, _pool, conn) = setup_conn().await;
        insert_event(&conn, 1000, EventType::Resume, 1000, "org.mozilla.Firefox").await;

        let seed = EventDao::get_pre_midnight_seed(&conn, 1000, 2000)
            .await
            .expect("seed query");

        assert_eq!(seed, PreMidnightSeed::absent());
    }

    /// Given no events, when the seed is queried, then no seed.
    #[tokio::test]
    async fn empty_history_returns_absent() {
        let (_tmp, _pool, conn) = setup_conn().await;

        let seed = EventDao::get_pre_midnight_seed(&conn, 1000, 2000)
            .await
            .expect("seed query");

        assert_eq!(seed, PreMidnightSeed::absent());
    }

    /// Given a Focus exactly at the bound, when the seed is queried with
    /// that bound, then it is excluded (strictly before).
    #[tokio::test]
    async fn focus_at_bound_is_excluded() {
        let (_tmp, _pool, conn) = setup_conn().await;
        insert_event(&conn, 1000, EventType::Focus, 2000, "org.mozilla.Firefox").await;

        let seed = EventDao::get_pre_midnight_seed(&conn, 1000, 2000)
            .await
            .expect("seed query");

        assert_eq!(seed, PreMidnightSeed::absent());
    }

    /// Given another user's open Focus, when the seed is queried for this
    /// user, then no seed; for that user, the seed is returned.
    #[tokio::test]
    async fn other_user_rows_are_ignored() {
        let (_tmp, _pool, conn) = setup_conn().await;
        insert_event(&conn, 1001, EventType::Focus, 1000, "org.mozilla.Firefox").await;

        let wrong_user = EventDao::get_pre_midnight_seed(&conn, 1000, 2000)
            .await
            .expect("seed query");
        let owner = EventDao::get_pre_midnight_seed(&conn, 1001, 2000)
            .await
            .expect("seed query");

        assert_eq!(wrong_user, PreMidnightSeed::absent());
        assert!(owner.found);
        assert_eq!(owner.timestamp, 1000);
    }

    /// Given more Resume rows than one batch after an open Focus, when the
    /// seed is queried, then the backward walk crosses batches and finds it.
    #[tokio::test]
    async fn walk_crosses_batches_past_resume_rows() {
        let (_tmp, _pool, conn) = setup_conn().await;
        insert_event(&conn, 1000, EventType::Focus, 1000, "org.mozilla.Firefox").await;
        for offset in 1..=70i64 {
            insert_event(
                &conn,
                1000,
                EventType::Resume,
                1000 + offset,
                "org.mozilla.Firefox",
            )
            .await;
        }

        let seed = EventDao::get_pre_midnight_seed(&conn, 1000, 2000)
            .await
            .expect("seed query");

        assert!(seed.found);
        assert_eq!(seed.timestamp, 1000);
    }

    /// Given a full batch of Resume rows sharing one timestamp after an
    /// open Focus, when the seed is queried, then the keyset tiebreak on
    /// `id` advances past the same-timestamp rows and finds the Focus.
    #[tokio::test]
    async fn walk_crosses_same_timestamp_boundary() {
        let (_tmp, _pool, conn) = setup_conn().await;
        insert_event(&conn, 1000, EventType::Focus, 1000, "org.mozilla.Firefox").await;
        for _ in 0..70 {
            insert_event(&conn, 1000, EventType::Resume, 1500, "org.mozilla.Firefox").await;
        }

        let seed = EventDao::get_pre_midnight_seed(&conn, 1000, 2000)
            .await
            .expect("seed query");

        assert!(seed.found);
        assert_eq!(seed.timestamp, 1000);
    }
}
