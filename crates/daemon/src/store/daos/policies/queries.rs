//! Internal query helpers for the policy repository (take an explicit
//! `&DbConn` argument so the transaction methods can share a connection).

use std::collections::HashMap;

use turso::params_from_iter;
use wellbeing_core::{DomainPattern, Uid};

use crate::policy::data::insert::{NewPolicy, UpdatePolicy};
use crate::policy::data::models::{PolicyTableRow, ScheduleRow};
use crate::store::connection::DbConn;
use crate::store::schema_constants::{policies, policy_schedules};

/// Get the user_id that owns a policy (for auth checks).
pub(crate) async fn get_policy_user(conn: &DbConn, id: i32) -> anyhow::Result<i32> {
    let sql = format!(
        "SELECT {} FROM {} WHERE {} = ?1",
        policies::USER_ID,
        policies::TABLE,
        policies::ID,
    );

    let mut result = conn.query(&sql, (id,)).await?;
    if let Some(row) = result.next().await? {
        Ok(row.get(0)?)
    } else {
        anyhow::bail!("policy not found")
    }
}

/// Map one selected row (the shared 12-column policy list) to a table row.
fn policy_table_row(row: &turso::Row) -> anyhow::Result<PolicyTableRow> {
    Ok(PolicyTableRow {
        id: row.get::<i32>(0)?,
        name: row.get::<String>(1)?,
        priority: row.get::<i32>(2)?,
        effect: row.get::<i32>(3)?,
        target_type: row.get::<i32>(4)?,
        app_id: row.get::<Option<i32>>(5)?,
        category: row.get::<Option<i32>>(6)?,
        domain_pattern: row.get::<Option<String>>(7)?,
        domain_pattern_rev: row.get::<Option<String>>(8)?,
        time_limit_minutes: row.get::<Option<i32>>(9)?,
        user_id: row.get::<i32>(10)?,
        created_by: row.get::<i32>(11)?,
    })
}

/// Shared 12-column SELECT list, in `policy_table_row` order.
const POLICY_COLUMNS: [&str; 12] = [
    policies::ID,
    policies::NAME,
    policies::PRIORITY,
    policies::EFFECT,
    policies::TARGET_TYPE,
    policies::APP_ID,
    policies::CATEGORY,
    policies::DOMAIN_PATTERN,
    policies::DOMAIN_PATTERN_REV,
    policies::TIME_LIMIT_MINUTES,
    policies::USER_ID,
    policies::CREATED_BY,
];

/// Whether any schedule window for a policy is active (none = always active).
fn schedule_matches(schedules: Option<&Vec<&ScheduleRow>>, day_mask: i32, minute: i32) -> bool {
    match schedules {
        None => true,
        Some(scheds) => scheds.iter().any(|s| {
            let day_match = (s.day_mask & day_mask) != 0;
            let time_match = if s.start_minute < s.end_minute {
                minute >= s.start_minute && minute < s.end_minute
            } else {
                minute >= s.start_minute || minute < s.end_minute
            };
            day_match && time_match
        }),
    }
}

/// Load schedules for `rows` and keep only policies active at day/minute.
async fn filter_active_by_schedule(
    conn: &DbConn,
    rows: Vec<PolicyTableRow>,
    day_mask: i32,
    minute: i32,
) -> anyhow::Result<Vec<PolicyTableRow>> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let policy_ids: Vec<i32> = rows.iter().map(|r| r.id).collect();
    let schedule_rows: Vec<ScheduleRow> = load_schedules(conn, &policy_ids).await?;
    let mut schedule_map: HashMap<i32, Vec<&ScheduleRow>> = HashMap::new();
    for sr in &schedule_rows {
        schedule_map.entry(sr.policy_id).or_default().push(sr);
    }
    Ok(rows
        .into_iter()
        .filter(|row| schedule_matches(schedule_map.get(&row.id), day_mask, minute))
        .collect())
}

/// Hot-path: return ALL matching policies for an app, pre-sorted by priority.
/// `category_discriminants` are the integer values of the `Category` enum
/// (0=Productivity…6=Uncategorized) for the app's resolved categories.
pub(crate) async fn resolve_policies_for_app_full(
    conn: &DbConn,
    app_id: i32,
    category_discriminants: &[i32],
    uid: Uid,
    day_mask: i32,
    minute: i32,
) -> anyhow::Result<Vec<PolicyTableRow>> {
    let user_id = uid.0 as i32;

    let mut target_conditions: Vec<String> = vec![
        format!(
            "({}.{} = 0 AND {}.{} = ?)",
            policies::TABLE,
            policies::TARGET_TYPE,
            policies::TABLE,
            policies::APP_ID
        ),
        format!("{}.{} = 3", policies::TABLE, policies::TARGET_TYPE),
    ];

    if !category_discriminants.is_empty() {
        target_conditions.push(format!(
            "({}.{} = 1 AND {}.{} IN ({}))",
            policies::TABLE,
            policies::TARGET_TYPE,
            policies::TABLE,
            policies::CATEGORY,
            category_discriminants
                .iter()
                .map(|_| "?")
                .collect::<Vec<_>>()
                .join(", "),
        ));
    }

    let where_clause = format!(
        "{}.{} = ? AND ({})",
        policies::TABLE,
        policies::USER_ID,
        target_conditions.join(" OR "),
    );

    let columns = POLICY_COLUMNS.join(", ");

    let sql = format!(
        "SELECT {columns} FROM {} WHERE {} ORDER BY {} ASC, {} ASC",
        policies::TABLE,
        where_clause,
        policies::TARGET_TYPE,
        policies::PRIORITY,
    );

    let mut params: Vec<turso::Value> = Vec::new();
    params.push(user_id.into());
    params.push(app_id.into());
    for &cat_val in category_discriminants {
        params.push(cat_val.into());
    }

    let mut result = conn.query(&sql, params_from_iter(params)).await?;
    let mut table_rows = Vec::new();
    while let Some(row) = result.next().await? {
        table_rows.push(policy_table_row(&row)?);
    }

    filter_active_by_schedule(conn, table_rows, day_mask, minute).await
}

/// Label-wise prefix test on reversed patterns, without allocating:
/// `focused_rev` equals `rev` or continues past it at a label boundary.
fn rev_prefix_hit(focused_rev: &str, rev: &str) -> bool {
    focused_rev == rev
        || (focused_rev.len() > rev.len()
            && focused_rev.starts_with(rev)
            && focused_rev.as_bytes()[rev.len()] == b'.')
}

/// Whether a candidate row applies to `domain`: `Any` always does, a
/// `Domain` row only when its pattern suffix-matches the focused domain.
/// `focused_rev` is the focused domain's reversed form, computed once
/// by the caller. Rows carrying a reversed value were computed from the
/// normalized stored pattern at write/backfill time and already passed
/// the SQL prefix filter, so a label-wise prefix hit is exactly suffix
/// matching — no re-validation or pattern reconstruction per row. Only
/// NULL-reversed rows (never backfilled) take the validating path.
fn domain_row_matches(row: &PolicyTableRow, domain: &DomainPattern, focused_rev: &str) -> bool {
    if row.target_type == 3 {
        return true;
    }
    if row.target_type != 2 {
        return false;
    }
    if let Some(rev) = &row.domain_pattern_rev {
        return rev_prefix_hit(focused_rev, rev);
    }
    row.domain_pattern
        .as_deref()
        .and_then(|p| DomainPattern::new(p).ok())
        .is_some_and(|pattern| pattern.matches(domain))
}

/// Hot-path: return active policies for a focused domain, priority-sorted.
///
/// SQL narrows to reversed-prefix candidates (plus NULL-reversed rows);
/// every candidate is then post-filtered with [`DomainPattern::matches`].
pub(crate) async fn resolve_policies_for_domain(
    conn: &DbConn,
    domain: &DomainPattern,
    uid: Uid,
    day_mask: i32,
    minute: i32,
) -> anyhow::Result<Vec<PolicyTableRow>> {
    let focused_rev = domain.reversed();
    let columns = POLICY_COLUMNS.join(", ");
    let sql = format!(
        "SELECT {columns} FROM {} WHERE {} = ? AND ({} = 3 OR ({} = 2 AND \
         ({} IS NULL OR ? = {} OR ? LIKE ({} || '.%')))) ORDER BY {} ASC",
        policies::TABLE,
        policies::USER_ID,
        policies::TARGET_TYPE,
        policies::TARGET_TYPE,
        policies::DOMAIN_PATTERN_REV,
        policies::DOMAIN_PATTERN_REV,
        policies::DOMAIN_PATTERN_REV,
        policies::PRIORITY,
    );
    let mut result = conn
        .query(
            &sql,
            (uid.0 as i32, focused_rev.clone(), focused_rev.clone()),
        )
        .await?;
    let mut rows = Vec::new();
    while let Some(row) = result.next().await? {
        rows.push(policy_table_row(&row)?);
    }
    let candidates: Vec<PolicyTableRow> = rows
        .into_iter()
        .filter(|row| domain_row_matches(row, domain, &focused_rev))
        .collect();
    filter_active_by_schedule(conn, candidates, day_mask, minute).await
}

/// Read all policies, optionally filtered by user_id.
pub(crate) async fn read_policies(
    conn: &DbConn,
    caller_root: bool,
    user_id: i32,
) -> anyhow::Result<Vec<PolicyTableRow>> {
    let sql = if caller_root {
        format!(
            "SELECT {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM {} ORDER BY {} ASC, {} ASC",
            policies::ID,
            policies::NAME,
            policies::PRIORITY,
            policies::EFFECT,
            policies::TARGET_TYPE,
            policies::APP_ID,
            policies::CATEGORY,
            policies::DOMAIN_PATTERN,
            policies::DOMAIN_PATTERN_REV,
            policies::TIME_LIMIT_MINUTES,
            policies::USER_ID,
            policies::CREATED_BY,
            policies::TABLE,
            policies::TARGET_TYPE,
            policies::PRIORITY,
        )
    } else {
        format!(
            "SELECT {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM {} WHERE {} = ? ORDER BY {} ASC, {} ASC",
            policies::ID,
            policies::NAME,
            policies::PRIORITY,
            policies::EFFECT,
            policies::TARGET_TYPE,
            policies::APP_ID,
            policies::CATEGORY,
            policies::DOMAIN_PATTERN,
            policies::DOMAIN_PATTERN_REV,
            policies::TIME_LIMIT_MINUTES,
            policies::USER_ID,
            policies::CREATED_BY,
            policies::TABLE,
            policies::USER_ID,
            policies::TARGET_TYPE,
            policies::PRIORITY,
        )
    };

    let mut result = if caller_root {
        conn.query(&sql, ()).await?
    } else {
        conn.query(&sql, (user_id,)).await?
    };

    let mut table_rows = Vec::new();
    while let Some(row) = result.next().await? {
        table_rows.push(policy_table_row(&row)?);
    }

    Ok(table_rows)
}

/// Create a policy within a transaction (returns PolicyId).
pub(crate) async fn create_policy(
    conn: &DbConn,
    new: NewPolicy,
) -> anyhow::Result<wellbeing_core::PolicyId> {
    let sql = format!(
        "INSERT INTO {} ({}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) \
         RETURNING {}",
        policies::TABLE,
        policies::NAME,
        policies::PRIORITY,
        policies::EFFECT,
        policies::TARGET_TYPE,
        policies::APP_ID,
        policies::CATEGORY,
        policies::DOMAIN_PATTERN,
        policies::DOMAIN_PATTERN_REV,
        policies::TIME_LIMIT_MINUTES,
        policies::USER_ID,
        policies::CREATED_BY,
        policies::ID,
    );

    let mut result = conn
        .query(
            &sql,
            (
                new.name,
                new.priority,
                new.effect,
                new.target_type,
                new.app_id,
                new.category,
                new.domain_pattern,
                new.domain_pattern_rev,
                new.time_limit_minutes,
                new.user_id,
                new.created_by,
            ),
        )
        .await?;

    if let Some(row) = result.next().await? {
        Ok(wellbeing_core::PolicyId(row.get::<i32>(0)? as i64))
    } else {
        anyhow::bail!("failed to create policy")
    }
}

/// Update a policy within a transaction; returns true if a row was updated.
pub(crate) async fn update_policy(
    conn: &DbConn,
    id: i32,
    changes: UpdatePolicy,
) -> anyhow::Result<bool> {
    let mut set_clauses = Vec::new();
    let mut params: Vec<turso::Value> = Vec::new();

    if let Some(name) = changes.name {
        set_clauses.push(format!("{} = ?", policies::NAME));
        params.push(name.into());
    }
    if let Some(priority) = changes.priority {
        set_clauses.push(format!("{} = ?", policies::PRIORITY));
        params.push(priority.into());
    }
    if let Some(effect) = changes.effect {
        set_clauses.push(format!("{} = ?", policies::EFFECT));
        params.push(effect.into());
    }
    if let Some(target_type) = changes.target_type {
        set_clauses.push(format!("{} = ?", policies::TARGET_TYPE));
        params.push(target_type.into());
    }
    if let Some(app_id) = changes.app_id {
        set_clauses.push(format!("{} = ?", policies::APP_ID));
        params.push(app_id.into());
    }
    if let Some(category) = changes.category {
        set_clauses.push(format!("{} = ?", policies::CATEGORY));
        params.push(category.into());
    }
    if let Some(domain_pattern) = changes.domain_pattern {
        set_clauses.push(format!("{} = ?", policies::DOMAIN_PATTERN));
        params.push(domain_pattern.into());
    }
    if let Some(domain_pattern_rev) = changes.domain_pattern_rev {
        set_clauses.push(format!("{} = ?", policies::DOMAIN_PATTERN_REV));
        params.push(match domain_pattern_rev {
            Some(rev) => turso::Value::Text(rev),
            None => turso::Value::Null,
        });
    }
    if let Some(time_limit_minutes) = changes.time_limit_minutes {
        set_clauses.push(format!("{} = ?", policies::TIME_LIMIT_MINUTES));
        params.push(time_limit_minutes.into());
    }

    if set_clauses.is_empty() {
        return Ok(false);
    }

    let sql = format!(
        "UPDATE {} SET {} WHERE {} = ?",
        policies::TABLE,
        set_clauses.join(", "),
        policies::ID,
    );

    params.push(id.into());

    let rows_affected = conn.execute(&sql, params_from_iter(params)).await?;
    Ok(rows_affected > 0)
}

/// Resolve a category name to its `Category` enum discriminant.
/// Returns `None` when the name is empty or no matching category exists.
pub(crate) fn resolve_category_name_to_discriminant(name: &str) -> Option<i32> {
    if name.is_empty() {
        return None;
    }
    // Match against known Category names (case-sensitive).
    match name {
        "Productivity" => Some(0),
        "Communication" => Some(1),
        "Entertainment" => Some(2),
        "Social" => Some(3),
        "Development" => Some(4),
        "Utilities" => Some(5),
        "Uncategorized" => Some(6),
        _ => None,
    }
}

/// Delete a policy within a transaction; returns true if a row was deleted.
pub(crate) async fn delete_policy(conn: &DbConn, id: i32) -> anyhow::Result<bool> {
    let sql = format!("DELETE FROM {} WHERE {} = ?", policies::TABLE, policies::ID,);

    let rows_affected = conn.execute(&sql, (id,)).await?;
    Ok(rows_affected > 0)
}

pub(crate) async fn load_schedules(
    conn: &DbConn,
    policy_ids: &[i32],
) -> anyhow::Result<Vec<ScheduleRow>> {
    if policy_ids.is_empty() {
        return Ok(Vec::new());
    }

    let placeholders: Vec<String> = policy_ids.iter().map(|_| "?".to_string()).collect();
    let sql = format!(
        "SELECT {}, {}, {}, {} FROM {} WHERE {} IN ({})",
        policy_schedules::POLICY_ID,
        policy_schedules::START_MINUTE,
        policy_schedules::END_MINUTE,
        policy_schedules::DAY_MASK,
        policy_schedules::TABLE,
        policy_schedules::POLICY_ID,
        placeholders.join(", "),
    );

    let mut result = conn
        .query(&sql, params_from_iter(policy_ids.to_vec()))
        .await?;
    let mut rows = Vec::new();
    while let Some(row) = result.next().await? {
        rows.push(ScheduleRow {
            policy_id: row.get(0)?,
            start_minute: row.get(1)?,
            end_minute: row.get(2)?,
            day_mask: row.get(3)?,
        });
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use wellbeing_core::{DomainPattern, Uid};

    use crate::store::DbPool;
    use crate::store::StoreBuilder;

    async fn setup_conn() -> (TempDir, DbPool, DbConn) {
        let tmp = TempDir::new().expect("temp dir");
        let pool = StoreBuilder::new(tmp.path().join("test.db"))
            .build()
            .await
            .expect("build store");
        let conn = pool.client().await.expect("client");
        (tmp, pool, conn)
    }

    async fn insert_domain_policy(conn: &DbConn, domain: &str, uid: i32, priority: i32) -> i64 {
        let pattern = DomainPattern::new(domain).expect("valid domain");
        let id = create_policy(
            conn,
            NewPolicy {
                name: format!("domain-{domain}-{uid}"),
                priority,
                effect: 1,
                target_type: 2,
                app_id: None,
                category: None,
                domain_pattern: Some(pattern.to_string()),
                domain_pattern_rev: Some(pattern.reversed()),
                time_limit_minutes: None,
                user_id: uid,
                created_by: uid,
            },
        )
        .await
        .expect("create domain policy");
        id.0
    }

    async fn insert_any_policy(conn: &DbConn, uid: i32, priority: i32) -> i64 {
        let id = create_policy(
            conn,
            NewPolicy {
                name: format!("any-{uid}"),
                priority,
                effect: 0,
                target_type: 3,
                app_id: None,
                category: None,
                domain_pattern: None,
                domain_pattern_rev: None,
                time_limit_minutes: None,
                user_id: uid,
                created_by: uid,
            },
        )
        .await
        .expect("create any policy");
        id.0
    }

    fn ids(rows: &[PolicyTableRow]) -> Vec<i32> {
        rows.iter().map(|r| r.id).collect()
    }

    #[tokio::test]
    async fn resolve_for_domain_subdomain_any_and_user_scope() {
        // Given domain + Any policies for uid 1000 and a domain policy for uid 1001.
        let (_tmp, _pool, conn) = setup_conn().await;
        let domain_id = insert_domain_policy(&conn, "youtube.com", 1000, 100).await;
        let any_id = insert_any_policy(&conn, 1000, 50).await;
        let _other = insert_domain_policy(&conn, "youtube.com", 1001, 10).await;

        // When resolving a subdomain for uid 1000, Then Any and the domain
        // policy match (priority order), and the other user's row is absent.
        let focused = DomainPattern::new("www.youtube.com").unwrap();
        let rows = resolve_policies_for_domain(&conn, &focused, Uid(1000), 2, 600)
            .await
            .expect("resolve");
        assert_eq!(ids(&rows), vec![any_id as i32, domain_id as i32]);
    }

    #[tokio::test]
    async fn resolve_for_domain_excludes_non_suffix_and_inactive_schedule() {
        // Given a domain policy on an inactive schedule (00:00-05:00).
        let (_tmp, _pool, conn) = setup_conn().await;
        let domain_id = insert_domain_policy(&conn, "youtube.com", 1000, 100).await;
        conn.execute(
            "INSERT INTO policy_schedules (policy_id, start_minute, end_minute, day_mask) \
             VALUES (?1, 0, 300, 127)",
            (domain_id as i32,),
        )
        .await
        .expect("insert schedule");
        let _any_id = insert_any_policy(&conn, 1000, 50).await;

        // When resolving a non-suffix host at minute 600, Then only Any remains.
        let focused = DomainPattern::new("xyoutube.com").unwrap();
        let rows = resolve_policies_for_domain(&conn, &focused, Uid(1000), 2, 600)
            .await
            .expect("resolve non-suffix");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].target_type, 3);

        // When resolving the real subdomain at minute 600, Then the inactive
        // schedule still excludes the domain policy.
        let focused = DomainPattern::new("www.youtube.com").unwrap();
        let rows = resolve_policies_for_domain(&conn, &focused, Uid(1000), 2, 600)
            .await
            .expect("resolve inactive");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].target_type, 3);

        // When the minute falls inside the window, Then the domain policy resolves.
        let rows = resolve_policies_for_domain(&conn, &focused, Uid(1000), 2, 120)
            .await
            .expect("resolve active");
        assert_eq!(rows.len(), 2);
    }

    #[tokio::test]
    async fn resolve_for_domain_backfills_missing_reversed_value() {
        // Given a pre-existing domain row whose reversed column is NULL.
        let (_tmp, _pool, conn) = setup_conn().await;
        let mut result = conn
            .query(
                "INSERT INTO policies (name, priority, effect, target_type, app_id, category, \
                 domain_pattern, domain_pattern_rev, user_id, created_by) \
                 VALUES ('raw', 100, 1, 2, NULL, NULL, 'example.org', NULL, 1000, 1000) \
                 RETURNING id",
                (),
            )
            .await
            .expect("raw insert");
        let raw_id: i32 = result
            .next()
            .await
            .expect("row")
            .expect("get")
            .get(0)
            .expect("id");
        drop(result);

        // When the backfill helper runs, Then the row resolves for a subdomain.
        crate::store::migrations::backfill_domain_pattern_revs(&conn)
            .await
            .expect("backfill");
        let focused = DomainPattern::new("www.example.org").unwrap();
        let rows = resolve_policies_for_domain(&conn, &focused, Uid(1000), 2, 600)
            .await
            .expect("resolve");
        assert_eq!(ids(&rows), vec![raw_id]);
    }
}
