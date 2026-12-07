use crate::models::{IncidentRecord, IncidentResponseItem, IncidentStreamItem, StreamRow};
use chrono::Utc;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteConnection, SqliteJournalMode, SqlitePool, SqlitePoolOptions,
};
use std::collections::HashMap;
use std::str::FromStr;
use std::time::Duration;

const EXPECTED_SCHEMA_VERSION: i32 = 1;

pub async fn init_db(database_url: &str) -> Result<SqlitePool, Box<dyn std::error::Error>> {
    let connection_options = SqliteConnectOptions::from_str(database_url)?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_millis(5000));

    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(connection_options)
        .await?;

    let version: i32 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&pool)
        .await?;
    if version == 0 {
        // Idempotent DDL; a fresh DB gets the schema and the version stamp atomically.
        let schema = format!(
            r#"
            CREATE TABLE IF NOT EXISTS alert_incidents (
                id INTEGER PRIMARY KEY,
                fingerprint TEXT NOT NULL,
                alertname TEXT NOT NULL,
                -- Denormalized from labels_json for direct SQL filtering. Empty string when absent.
                instance TEXT NOT NULL,
                job TEXT NOT NULL,
                state TEXT NOT NULL CHECK(state IN ('FIRING', 'RESOLVED')),
                starts_at INTEGER NOT NULL,
                ends_at INTEGER,
                duration_seconds INTEGER,
                last_seen_at INTEGER NOT NULL,
                resolved_by TEXT,
                labels_json TEXT NOT NULL,
                annotations_json TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_incidents_time_range
            ON alert_incidents (starts_at DESC, instance);

            CREATE INDEX IF NOT EXISTS idx_incidents_alertname
            ON alert_incidents (alertname, starts_at DESC);

            CREATE UNIQUE INDEX IF NOT EXISTS idx_incidents_active_unique
            ON alert_incidents (fingerprint) WHERE state = 'FIRING';

            CREATE UNIQUE INDEX IF NOT EXISTS idx_incidents_identity
            ON alert_incidents (fingerprint, starts_at);

            PRAGMA user_version = {EXPECTED_SCHEMA_VERSION};
            "#
        );
        let mut tx = pool.begin().await?;
        // Only the compile-time constant version is interpolated.
        sqlx::query(sqlx::AssertSqlSafe(schema))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    } else if version != EXPECTED_SCHEMA_VERSION {
        return Err(format!(
            "Database schema version {version} does not match expected {EXPECTED_SCHEMA_VERSION}. \
             Run scripts/migrate_from_promlens.py before starting amlog."
        )
        .into());
    }

    Ok(pool)
}

/// Opens a firing incident. Replays of the same episode are absorbed by the identity key.
#[allow(clippy::too_many_arguments)] // one arg per column written; a struct would only move them
pub async fn upsert_firing_incident(
    conn: &mut SqliteConnection,
    fingerprint: &str,
    alertname: &str,
    instance: &str,
    job: &str,
    starts_at: i64,
    labels_json: &str,
    annotations_json: Option<&str>,
) -> Result<(), sqlx::Error> {
    let now = Utc::now().timestamp();

    // A newer episode supersedes any older open one for the same fingerprint.
    sqlx::query(
        r#"
        UPDATE alert_incidents
        SET state = 'RESOLVED',
            ends_at = ?,
            duration_seconds = MAX(0, ? - starts_at),
            last_seen_at = ?,
            resolved_by = 'WEBHOOK'
        WHERE fingerprint = ? AND state = 'FIRING' AND starts_at < ?
        "#,
    )
    .bind(starts_at)
    .bind(starts_at)
    .bind(now)
    .bind(fingerprint)
    .bind(starts_at)
    .execute(&mut *conn)
    .await?;

    // A reconciler-closed episode that Alertmanager reports again comes back open. Webhook-closed
    // episodes stay closed, and nothing reopens while a newer FIRING row holds the fingerprint.
    sqlx::query(
        r#"
        UPDATE alert_incidents
        SET state = 'FIRING', ends_at = NULL, duration_seconds = NULL,
            resolved_by = NULL, last_seen_at = ?
        WHERE fingerprint = ? AND starts_at = ? AND resolved_by = 'RECONCILER'
          AND NOT EXISTS (
            SELECT 1 FROM alert_incidents AS f WHERE f.fingerprint = ? AND f.state = 'FIRING'
          )
        "#,
    )
    .bind(now)
    .bind(fingerprint)
    .bind(starts_at)
    .bind(fingerprint)
    .execute(&mut *conn)
    .await?;

    // Out-of-order older firing: absorbed into the newer open row, never a second FIRING row.
    sqlx::query(
        r#"
        INSERT INTO alert_incidents (
            fingerprint, alertname, instance, job,
            state, starts_at, ends_at, duration_seconds, last_seen_at,
            resolved_by, labels_json, annotations_json
        ) VALUES (?, ?, ?, ?, 'FIRING', ?, NULL, NULL, ?, NULL, ?, ?)
        ON CONFLICT (fingerprint, starts_at)
        DO UPDATE SET last_seen_at = excluded.last_seen_at
        ON CONFLICT (fingerprint) WHERE state = 'FIRING'
        DO UPDATE SET last_seen_at = excluded.last_seen_at
        "#,
    )
    .bind(fingerprint)
    .bind(alertname)
    .bind(instance)
    .bind(job)
    .bind(starts_at)
    .bind(now)
    .bind(labels_json)
    .bind(annotations_json)
    .execute(&mut *conn)
    .await?;

    Ok(())
}

/// Closes an episode from a webhook. Idempotent: a repeated resolve updates the same row.
#[allow(clippy::too_many_arguments)] // one arg per column written; a struct would only move them
pub async fn resolve_incident_by_webhook(
    conn: &mut SqliteConnection,
    fingerprint: &str,
    alertname: &str,
    instance: &str,
    job: &str,
    starts_at: i64,
    ends_at: i64,
    labels_json: &str,
    annotations_json: Option<&str>,
) -> Result<(), sqlx::Error> {
    let now = Utc::now().timestamp();
    let duration = ends_at.saturating_sub(starts_at).max(0);

    sqlx::query(
        r#"
        INSERT INTO alert_incidents (
            fingerprint, alertname, instance, job,
            state, starts_at, ends_at, duration_seconds, last_seen_at,
            resolved_by, labels_json, annotations_json
        ) VALUES (?, ?, ?, ?, 'RESOLVED', ?, ?, ?, ?, 'WEBHOOK', ?, ?)
        ON CONFLICT (fingerprint, starts_at)
        DO UPDATE SET state = 'RESOLVED',
            ends_at = excluded.ends_at,
            duration_seconds = excluded.duration_seconds,
            last_seen_at = excluded.last_seen_at,
            resolved_by = 'WEBHOOK'
        "#,
    )
    .bind(fingerprint)
    .bind(alertname)
    .bind(instance)
    .bind(job)
    .bind(starts_at)
    .bind(ends_at)
    .bind(duration)
    .bind(now)
    .bind(labels_json)
    .bind(annotations_json)
    .execute(&mut *conn)
    .await?;

    Ok(())
}

pub async fn get_all_firing_fingerprints(
    pool: &SqlitePool,
) -> Result<Vec<(String, i64, String, String)>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (String, i64, String, String)>(
        "SELECT fingerprint, last_seen_at, instance, alertname FROM alert_incidents WHERE state = 'FIRING'",
    )
    .fetch_all(pool)
    .await?;

    Ok(rows)
}

pub async fn resolve_zombie(pool: &SqlitePool, fingerprint: &str) -> Result<u64, sqlx::Error> {
    let now = Utc::now().timestamp();
    let result = sqlx::query(
        r#"
        UPDATE alert_incidents
        SET state = 'RESOLVED',
            ends_at = ?,
            duration_seconds = MAX(0, ? - starts_at),
            last_seen_at = ?,
            resolved_by = 'RECONCILER'
        WHERE fingerprint = ? AND state = 'FIRING'
        "#,
    )
    .bind(now)
    .bind(now)
    .bind(now)
    .bind(fingerprint)
    .execute(pool)
    .await?;

    Ok(result.rows_affected())
}

pub async fn count_incidents_by_state(pool: &SqlitePool) -> Result<(i64, i64), sqlx::Error> {
    let rows = sqlx::query_as::<_, (String, i64)>(
        "SELECT state, COUNT(*) FROM alert_incidents GROUP BY state",
    )
    .fetch_all(pool)
    .await?;
    let get = |s: &str| rows.iter().find(|(st, _)| st == s).map_or(0, |(_, n)| *n);
    Ok((get("FIRING"), get("RESOLVED")))
}

pub async fn query_active_incidents(
    pool: &SqlitePool,
    params: &HashMap<String, Vec<String>>,
) -> Result<Vec<IncidentResponseItem>, sqlx::Error> {
    let now = Utc::now().timestamp();
    let mut qb = sqlx::QueryBuilder::new("SELECT * FROM alert_incidents WHERE state = 'FIRING'");
    apply_attr_filters(&mut qb, params);
    qb.push(" ORDER BY starts_at DESC");
    let rows = qb
        .build_query_as::<IncidentRecord>()
        .fetch_all(pool)
        .await?;

    let items = rows.into_iter().map(|r| r.into_active_item(now)).collect();
    Ok(items)
}

fn is_valid_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn push_filter_clause(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    col_expr: &str,
    raw_values: &[String],
) {
    let mut pos: Vec<&str> = Vec::new();
    let mut neg: Vec<&str> = Vec::new();

    for raw in raw_values {
        let (is_neg, body) = match raw.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, raw.as_str()),
        };
        // '|' splits only a single param, for backward compatibility; repeated keys stay literal.
        let parts: Vec<&str> = if raw_values.len() == 1 {
            body.split('|').collect()
        } else {
            vec![body]
        };
        let target = if is_neg { &mut neg } else { &mut pos };
        target.extend(parts.into_iter().map(str::trim).filter(|p| !p.is_empty()));
    }

    // Positive and negated groups are ANDed: `state=FIRING&state=!RESOLVED` is FIRING only.
    push_value_group(qb, col_expr, &pos, false);
    push_value_group(qb, col_expr, &neg, true);
}

fn push_value_group(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    col_expr: &str,
    values: &[&str],
    negated: bool,
) {
    match (values, negated) {
        ([], _) => {}
        ([one], false) => {
            qb.push(" AND ").push(col_expr).push(" = ").push_bind(*one);
        }
        ([one], true) => {
            qb.push(" AND (")
                .push(col_expr)
                .push(" != ")
                .push_bind(*one)
                .push(" OR ")
                .push(col_expr)
                .push(" IS NULL)");
        }
        (many, false) => {
            qb.push(" AND ").push(col_expr).push(" IN (");
            let mut sep = qb.separated(", ");
            for v in many {
                sep.push_bind(*v);
            }
            qb.push(")");
        }
        (many, true) => {
            qb.push(" AND (").push(col_expr).push(" NOT IN (");
            let mut sep = qb.separated(", ");
            for v in many {
                sep.push_bind(*v);
            }
            qb.push(") OR ").push(col_expr).push(" IS NULL)");
        }
    }
}

const METADATA_WINDOW_SECS: i64 = 7 * 24 * 60 * 60;

/// Shared metadata window rule: `state=FIRING` ignores `from`/`to`; everything
/// else gets `[from, to]` on `starts_at`, defaulting to the last 7 days.
fn push_metadata_scope(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    state: Option<&str>,
    from: Option<i64>,
    to: Option<i64>,
) {
    if state == Some("FIRING") {
        // Literal, so the partial index is usable: no starts_at range here.
        qb.push(" AND state = 'FIRING'");
        return;
    }
    let now = Utc::now().timestamp();
    qb.push(" AND starts_at >= ")
        .push_bind(from.unwrap_or(now - METADATA_WINDOW_SECS));
    qb.push(" AND starts_at <= ").push_bind(to.unwrap_or(now));
    if state == Some("RESOLVED") {
        qb.push(" AND state = 'RESOLVED'");
    }
}

pub async fn get_metadata_keys(
    pool: &SqlitePool,
    state: Option<&str>,
    from: Option<i64>,
    to: Option<i64>,
) -> Result<Vec<String>, sqlx::Error> {
    let mut keys: Vec<String> = ["alertname", "instance", "job", "state", "resolved_by"]
        .iter()
        .map(|s| s.to_string())
        .collect();

    for (col, prefix) in [
        ("labels_json", "label."),
        ("annotations_json", "annotation."),
    ] {
        // Column names are compile-time constants; only the window values are bound.
        let mut qb = sqlx::QueryBuilder::new(format!(
            "SELECT DISTINCT j.key FROM alert_incidents, json_each(alert_incidents.{col}) AS j WHERE 1=1"
        ));
        push_metadata_scope(&mut qb, state, from, to);
        qb.push(" ORDER BY j.key LIMIT 200");
        let rows: Vec<String> = qb.build_query_scalar().fetch_all(pool).await?;
        keys.extend(
            rows.into_iter()
                .filter(|k| is_valid_identifier(k))
                .map(|k| format!("{prefix}{k}")),
        );
    }

    Ok(keys)
}

/// Returns `None` when `key` is not one of the whitelisted columns or a valid
/// `label.<k>` / `annotation.<k>` identifier.
fn metadata_value_expr(key: &str) -> Option<String> {
    match key {
        "alertname" | "instance" | "job" | "state" | "resolved_by" => Some(key.to_string()),
        _ => {
            if let Some(k) = key.strip_prefix("label.") {
                is_valid_identifier(k).then(|| format!("json_extract(labels_json, '$.{}')", k))
            } else if let Some(k) = key.strip_prefix("annotation.") {
                is_valid_identifier(k).then(|| format!("json_extract(annotations_json, '$.{}')", k))
            } else {
                None
            }
        }
    }
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

pub async fn get_metadata_values(
    pool: &SqlitePool,
    key: &str,
    q: Option<&str>,
    state: Option<&str>,
    from: Option<i64>,
    to: Option<i64>,
    limit: Option<i64>,
) -> Result<Option<Vec<String>>, sqlx::Error> {
    let Some(expr) = metadata_value_expr(key) else {
        return Ok(None);
    };
    // Migrated rows can hold numbers/booleans; CAST keeps sqlx decoding to String.
    let val_expr = format!("CAST({expr} AS TEXT)");

    let mut qb = sqlx::QueryBuilder::new("SELECT DISTINCT ");
    qb.push(&val_expr)
        .push(" AS val FROM alert_incidents WHERE 1=1");
    push_metadata_scope(&mut qb, state, from, to);
    qb.push(" AND ")
        .push(&val_expr)
        .push(" IS NOT NULL AND ")
        .push(&val_expr)
        .push(" != ''");
    if let Some(q) = q.filter(|q| !q.is_empty()) {
        qb.push(" AND ")
            .push(&val_expr)
            .push(" LIKE ")
            .push_bind(format!("%{}%", escape_like(q)))
            .push(" ESCAPE '\\'");
    }
    // A result alias is only standard SQL in ORDER BY.
    qb.push(" ORDER BY val ASC LIMIT ")
        .push_bind(limit.unwrap_or(50).clamp(1, 200));

    let rows: Vec<String> = qb.build_query_scalar().fetch_all(pool).await?;
    Ok(Some(rows))
}

fn param_i64(params: &HashMap<String, Vec<String>>, key: &str) -> Option<i64> {
    params
        .get(key)
        .and_then(|v| v.first())
        .and_then(|s| s.parse::<i64>().ok())
}

fn push_range(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    col: &str,
    from: Option<i64>,
    to: Option<i64>,
) {
    if let Some(f) = from {
        qb.push(" AND ").push(col).push(" >= ").push_bind(f);
    }
    if let Some(t) = to {
        qb.push(" AND ").push(col).push(" <= ").push_bind(t);
    }
}

/// Attribute filters only (no time range).
fn apply_attr_filters(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    params: &HashMap<String, Vec<String>>,
) {
    for (key, col) in [
        ("alertname", "alertname"),
        ("instance", "instance"),
        ("job", "job"),
        ("state", "state"),
        ("resolved_by", "resolved_by"),
    ] {
        if let Some(vals) = params.get(key) {
            push_filter_clause(qb, col, vals);
        }
    }

    // Arbitrary label filters: label.<key>=<val>; annotation filters: annotation.<key>=<val>
    for (k, v) in params {
        if let Some(label_key) = k.strip_prefix("label.") {
            if is_valid_identifier(label_key) {
                let col_expr = format!("json_extract(labels_json, '$.{}')", label_key);
                push_filter_clause(qb, &col_expr, v);
            } else {
                tracing::warn!("Ignored invalid label query key: {}", label_key);
            }
        } else if let Some(annotation_key) = k.strip_prefix("annotation.") {
            if is_valid_identifier(annotation_key) {
                let col_expr = format!("json_extract(annotations_json, '$.{}')", annotation_key);
                push_filter_clause(qb, &col_expr, v);
            } else {
                tracing::warn!("Ignored invalid annotation query key: {}", annotation_key);
            }
        }
    }
}

/// Grouped-view filters: attribute filters plus a starts_at range.
fn apply_incident_filters(
    qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    params: &HashMap<String, Vec<String>>,
) {
    push_range(
        qb,
        "starts_at",
        param_i64(params, "from"),
        param_i64(params, "to"),
    );
    apply_attr_filters(qb, params);
}

pub async fn count_incidents(
    pool: &SqlitePool,
    params: &HashMap<String, Vec<String>>,
) -> Result<i64, sqlx::Error> {
    let mut qb = sqlx::QueryBuilder::new("SELECT COUNT(*) FROM alert_incidents WHERE 1=1");
    apply_incident_filters(&mut qb, params);
    let count: i64 = qb.build_query_scalar().fetch_one(pool).await?;
    Ok(count)
}

pub async fn query_incident_history(
    pool: &SqlitePool,
    params: &HashMap<String, Vec<String>>,
    max_limit: i64,
) -> Result<Vec<IncidentResponseItem>, sqlx::Error> {
    let mut qb = sqlx::QueryBuilder::new("SELECT * FROM alert_incidents WHERE 1=1");
    apply_incident_filters(&mut qb, params);

    let limit = param_i64(params, "limit")
        .unwrap_or(max_limit)
        .clamp(1, max_limit);
    qb.push(" ORDER BY starts_at DESC LIMIT ").push_bind(limit);

    if let Some(offset) = param_i64(params, "offset") {
        qb.push(" OFFSET ").push_bind(offset.max(0));
    }

    let rows = qb
        .build_query_as::<IncidentRecord>()
        .fetch_all(pool)
        .await?;

    let items = rows.into_iter().map(|r| r.into_history_item()).collect();
    Ok(items)
}

/// Which stream legs a `state` filter keeps: (FIRING, RESOLVED). Positive values form a
/// set (empty means all states), negated values are subtracted from it, same as the
/// other filters.
fn stream_legs(params: &HashMap<String, Vec<String>>) -> (bool, bool) {
    let mut pos: Vec<&str> = Vec::new();
    let mut neg: Vec<&str> = Vec::new();
    for raw in params.get("state").into_iter().flatten() {
        let (is_neg, body) = match raw.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, raw.as_str()),
        };
        let target = if is_neg { &mut neg } else { &mut pos };
        target.extend(body.split('|').map(str::trim).filter(|p| !p.is_empty()));
    }
    let keep = |status: &str| (pos.is_empty() || pos.contains(&status)) && !neg.contains(&status);
    (keep("FIRING"), keep("RESOLVED"))
}

/// Stream view: one FIRING event per incident (at starts_at) and one RESOLVED event (at ends_at),
/// windowed per event and paginated in SQL.
pub async fn query_incident_stream(
    pool: &SqlitePool,
    params: &HashMap<String, Vec<String>>,
) -> Result<Vec<IncidentStreamItem>, sqlx::Error> {
    let (from, to) = (param_i64(params, "from"), param_i64(params, "to"));
    let limit = param_i64(params, "limit").unwrap_or(1000).clamp(1, 1000);
    let offset = param_i64(params, "offset").unwrap_or(0).max(0);

    // `state` and `resolved_by` describe the event, not the row: they pick legs here
    // and are not applied as column filters, which would leak FIRING events of
    // resolved incidents into a state=RESOLVED view.
    let (want_firing, want_resolved) = stream_legs(params);
    let has_resolved_by = params.get("resolved_by").is_some_and(|v| {
        v.iter()
            .any(|s| !s.trim_start_matches('!').trim().is_empty())
    });
    let firing_leg = want_firing && !has_resolved_by;
    let mut attrs = params.clone();
    attrs.remove("state");
    if !firing_leg && !want_resolved {
        return Ok(Vec::new());
    }

    let mut qb = sqlx::QueryBuilder::new("");
    if firing_leg {
        qb.push(
            "SELECT id, fingerprint, alertname, instance, job, 'FIRING' AS status, starts_at AS ts, \
             NULL AS duration_seconds, NULL AS resolved_by, labels_json, annotations_json, 1 AS type_rank \
             FROM alert_incidents WHERE 1=1",
        );
        apply_attr_filters(&mut qb, &attrs);
        push_range(&mut qb, "starts_at", from, to);
    }
    if want_resolved {
        if firing_leg {
            qb.push(" UNION ALL ");
        }
        qb.push(
            "SELECT id, fingerprint, alertname, instance, job, 'RESOLVED' AS status, ends_at AS ts, \
             duration_seconds, resolved_by, labels_json, annotations_json, 0 AS type_rank \
             FROM alert_incidents WHERE ends_at IS NOT NULL",
        );
        apply_attr_filters(&mut qb, &attrs);
        push_range(&mut qb, "ends_at", from, to);
    }

    // RESOLVED sorts above FIRING at the same timestamp (type_rank 0 < 1).
    qb.push(" ORDER BY ts DESC, type_rank ASC, alertname ASC, id DESC LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(offset);

    let rows = qb.build_query_as::<StreamRow>().fetch_all(pool).await?;
    Ok(rows.into_iter().map(StreamRow::into_item).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn firing(pool: &SqlitePool, fp: &str, alertname: &str, starts_at: i64) {
        let mut conn = pool.acquire().await.unwrap();
        let labels = format!("{{\"alertname\":\"{alertname}\"}}");
        upsert_firing_incident(
            &mut conn, fp, alertname, "host", "job", starts_at, &labels, None,
        )
        .await
        .unwrap();
    }

    async fn resolved(pool: &SqlitePool, fp: &str, alertname: &str, starts_at: i64, ends_at: i64) {
        let mut conn = pool.acquire().await.unwrap();
        resolve_incident_by_webhook(
            &mut conn, fp, alertname, "host", "job", starts_at, ends_at, "{}", None,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn test_db_upsert_and_resolve_lifecycle() {
        let pool = init_db("sqlite::memory:")
            .await
            .expect("Failed to create memory db");

        // 1. Upsert firing incident
        firing(&pool, "fp_test_1", "TestAlert", 1000).await;

        let active = query_active_incidents(&pool, &HashMap::new())
            .await
            .unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].fingerprint, "fp_test_1");
        assert_eq!(active[0].state, "FIRING");

        // 2. Resolve incident via webhook with clock skew simulation (ends_at < starts_at)
        resolved(&pool, "fp_test_1", "TestAlert", 1000, 990).await;

        let active_after = query_active_incidents(&pool, &HashMap::new())
            .await
            .unwrap();
        assert_eq!(active_after.len(), 0);

        let mut params = HashMap::new();
        params.insert("state".to_string(), vec!["RESOLVED".to_string()]);
        let history = query_incident_history(&pool, &params, 1000).await.unwrap();
        assert_eq!(history.len(), 1);
        // MAX(0, 990 - 1000) prevents negative duration
        assert_eq!(history[0].duration_seconds, Some(0));
        assert_eq!(history[0].resolved_by.as_deref(), Some("WEBHOOK"));

        // 3. Test count_incidents with dynamic filter
        let count_resolved = count_incidents(&pool, &params).await.unwrap();
        assert_eq!(count_resolved, 1);

        let mut count_filter = HashMap::new();
        count_filter.insert("label.alertname".to_string(), vec!["TestAlert".to_string()]);
        let count_filtered = count_incidents(&pool, &count_filter).await.unwrap();
        assert_eq!(count_filtered, 1);

        let mut non_matching = HashMap::new();
        non_matching.insert("label.branch".to_string(), vec!["NonExistent".to_string()]);
        let count_zero = count_incidents(&pool, &non_matching).await.unwrap();
        assert_eq!(count_zero, 0);

        // 4. Test Multi-Value OR (|) and Negation (!) filters
        // Insert second incident for Bandung
        {
            let mut conn = pool.acquire().await.unwrap();
            upsert_firing_incident(
                &mut conn,
                "fp_test_2",
                "DiskFull",
                "host2",
                "job2",
                1100,
                "{\"alertname\":\"DiskFull\",\"branch\":\"Bandung\"}",
                None,
            )
            .await
            .unwrap();
        }

        // Multi-value OR on alertname: TestAlert|DiskFull (should find 2 records: 1 resolved, 1 firing)
        let mut or_params = HashMap::new();
        or_params.insert(
            "alertname".to_string(),
            vec!["TestAlert|DiskFull".to_string()],
        );
        let or_history = query_incident_history(&pool, &or_params, 1000)
            .await
            .unwrap();
        assert_eq!(or_history.len(), 2);
        let or_count = count_incidents(&pool, &or_params).await.unwrap();
        assert_eq!(or_count, 2);

        // Negation on state: !RESOLVED -> should only return FIRING incident
        let mut not_params = HashMap::new();
        not_params.insert("state".to_string(), vec!["!RESOLVED".to_string()]);
        let not_history = query_incident_history(&pool, &not_params, 1000)
            .await
            .unwrap();
        assert_eq!(not_history.len(), 1);
        assert_eq!(not_history[0].alertname, "DiskFull");
        assert_eq!(not_history[0].state, "FIRING");
        let not_count = count_incidents(&pool, &not_params).await.unwrap();
        assert_eq!(not_count, 1);

        // Repeated param for alertname: ["TestAlert", "DiskFull"]
        let mut http_multi_params = HashMap::new();
        http_multi_params.insert(
            "alertname".to_string(),
            vec!["TestAlert".to_string(), "DiskFull".to_string()],
        );
        let http_multi_count = count_incidents(&pool, &http_multi_params).await.unwrap();
        assert_eq!(http_multi_count, 2);

        // Literal pipe with repeated param: ["Server|01", "Server|02"]
        {
            let mut conn = pool.acquire().await.unwrap();
            upsert_firing_incident(
                &mut conn,
                "fp_test_pipe",
                "PipeAlert",
                "host3",
                "job3",
                1200,
                "{\"site\":\"Server|01\"}",
                None,
            )
            .await
            .unwrap();
        }
        let mut pipe_params = HashMap::new();
        pipe_params.insert(
            "label.site".to_string(),
            vec!["Server|01".to_string(), "Server|02".to_string()],
        );
        let pipe_count = count_incidents(&pool, &pipe_params).await.unwrap();
        assert_eq!(pipe_count, 1);
    }

    #[tokio::test]
    async fn test_duplicate_resolve_is_idempotent() {
        let pool = init_db("sqlite::memory:").await.unwrap();
        firing(&pool, "fp_dup", "Dup", 1000).await;
        resolved(&pool, "fp_dup", "Dup", 1000, 1100).await;
        resolved(&pool, "fp_dup", "Dup", 1000, 1100).await;

        let all = query_incident_history(&pool, &HashMap::new(), 1000)
            .await
            .unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].state, "RESOLVED");
    }

    #[tokio::test]
    async fn test_newer_firing_closes_older_episode() {
        let pool = init_db("sqlite::memory:").await.unwrap();
        firing(&pool, "fp_new", "New", 1000).await;
        firing(&pool, "fp_new", "New", 2000).await;
        // Out-of-order older firing is absorbed, not a second open row
        firing(&pool, "fp_new", "New", 1500).await;

        let active = query_active_incidents(&pool, &HashMap::new())
            .await
            .unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].starts_at, 2000);

        let all = query_incident_history(&pool, &HashMap::new(), 1000)
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
        let old = all.iter().find(|i| i.starts_at == 1000).unwrap();
        assert_eq!(old.state, "RESOLVED");
        assert_eq!(old.ends_at, Some(2000));
    }

    #[tokio::test]
    async fn test_reconciler_closed_episode_reopens_on_replay() {
        let pool = init_db("sqlite::memory:").await.unwrap();
        firing(&pool, "fp_zombie", "Zombie", 1000).await;
        assert_eq!(resolve_zombie(&pool, "fp_zombie").await.unwrap(), 1);
        firing(&pool, "fp_zombie", "Zombie", 1000).await;
        let active = query_active_incidents(&pool, &HashMap::new())
            .await
            .unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].state, "FIRING");

        // A webhook-closed episode must stay closed when the same firing replays.
        firing(&pool, "fp_hook", "Hook", 2000).await;
        resolved(&pool, "fp_hook", "Hook", 2000, 2100).await;
        firing(&pool, "fp_hook", "Hook", 2000).await;
        let hook_only = params(&[("alertname", "Hook")]);
        assert!(query_active_incidents(&pool, &hook_only)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn test_history_max_limit_caps_rows() {
        let pool = init_db("sqlite::memory:").await.unwrap();
        for i in 0..1001 {
            firing(&pool, &format!("fp_{i}"), "Many", 1000 + i).await;
        }
        let all = query_incident_history(&pool, &HashMap::new(), 100_000)
            .await
            .unwrap();
        assert_eq!(all.len(), 1001);
        let capped = query_incident_history(&pool, &HashMap::new(), 1000)
            .await
            .unwrap();
        assert_eq!(capped.len(), 1000);
    }

    #[tokio::test]
    async fn test_stream_pagination_in_sql() {
        let pool = init_db("sqlite::memory:").await.unwrap();
        firing(&pool, "fp_a", "A", 100).await;
        resolved(&pool, "fp_a", "A", 100, 300).await;
        firing(&pool, "fp_b", "B", 200).await;

        // Events: FIRING A@100, FIRING B@200, RESOLVED A@300 -> newest first
        let mut params = HashMap::new();
        params.insert("view".to_string(), vec!["stream".to_string()]);
        let all = query_incident_stream(&pool, &params).await.unwrap();
        let order: Vec<(&str, i64)> = all
            .iter()
            .map(|e| (e.status.as_str(), e.timestamp))
            .collect();
        assert_eq!(
            order,
            vec![("RESOLVED", 300), ("FIRING", 200), ("FIRING", 100)]
        );

        params.insert("limit".to_string(), vec!["1".to_string()]);
        params.insert("offset".to_string(), vec!["1".to_string()]);
        let page = query_incident_stream(&pool, &params).await.unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].timestamp, 200);

        // Window [150, 250] keeps only FIRING B@200
        let mut windowed = HashMap::new();
        windowed.insert("from".to_string(), vec!["150".to_string()]);
        windowed.insert("to".to_string(), vec!["250".to_string()]);
        let w = query_incident_stream(&pool, &windowed).await.unwrap();
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].alertname, "B");
    }

    #[tokio::test]
    async fn test_stream_state_and_resolved_by_pick_legs() {
        let pool = init_db("sqlite::memory:").await.unwrap();
        firing(&pool, "fp_a", "A", 100).await;
        resolved(&pool, "fp_a", "A", 100, 300).await;
        firing(&pool, "fp_b", "B", 200).await;
        firing(&pool, "fp_c", "C", 50).await;
        resolved(&pool, "fp_c", "C", 50, 400).await;
        sqlx::query(
            "UPDATE alert_incidents SET resolved_by = 'RECONCILER' WHERE fingerprint = 'fp_c'",
        )
        .execute(&pool)
        .await
        .unwrap();

        let run = |pairs: &[(&str, &str)]| {
            let mut params = HashMap::new();
            for (k, v) in pairs {
                params
                    .entry(k.to_string())
                    .or_insert_with(Vec::new)
                    .push(v.to_string());
            }
            let pool = pool.clone();
            async move {
                query_incident_stream(&pool, &params)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|e| format!("{}:{}", e.status, e.alertname))
                    .collect::<Vec<String>>()
            }
        };

        // Events newest first: RESOLVED C@400, RESOLVED A@300, FIRING B@200, FIRING A@100, FIRING C@50.
        assert_eq!(
            run(&[]).await,
            [
                "RESOLVED:C",
                "RESOLVED:A",
                "FIRING:B",
                "FIRING:A",
                "FIRING:C"
            ]
        );
        // state=!RESOLVED keeps only the FIRING leg, even for resolved incidents.
        assert_eq!(
            run(&[("state", "!RESOLVED")]).await,
            ["FIRING:B", "FIRING:A", "FIRING:C"]
        );
        assert_eq!(
            run(&[("state", "RESOLVED")]).await,
            ["RESOLVED:C", "RESOLVED:A"]
        );
        assert_eq!(
            run(&[("state", "!FIRING")]).await,
            ["RESOLVED:C", "RESOLVED:A"]
        );
        assert_eq!(
            run(&[("state", "FIRING|RESOLVED")]).await,
            [
                "RESOLVED:C",
                "RESOLVED:A",
                "FIRING:B",
                "FIRING:A",
                "FIRING:C"
            ]
        );
        // Any resolved_by filter drops the FIRING leg and filters only RESOLVED.
        assert_eq!(run(&[("resolved_by", "RECONCILER")]).await, ["RESOLVED:C"]);
        assert_eq!(run(&[("resolved_by", "!RECONCILER")]).await, ["RESOLVED:A"]);
        // from/to filter each leg by its own timestamp: FIRING by starts_at, RESOLVED by ends_at.
        assert_eq!(run(&[("from", "250"), ("to", "350")]).await, ["RESOLVED:A"]);
    }

    #[tokio::test]
    async fn test_state_firing_and_not_resolved_intersect_in_grouped_and_stream() {
        let pool = init_db("sqlite::memory:").await.unwrap();
        firing(&pool, "fp_a", "A", 100).await;
        resolved(&pool, "fp_a", "A", 100, 300).await;
        firing(&pool, "fp_b", "B", 200).await;

        let mut params = HashMap::new();
        params.insert(
            "state".to_string(),
            vec!["FIRING".to_string(), "!RESOLVED".to_string()],
        );

        // Grouped history and count: only the still-open incident B.
        let history = query_incident_history(&pool, &params, 1000).await.unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].alertname, "B");
        assert_eq!(count_incidents(&pool, &params).await.unwrap(), 1);

        // Stream: only the FIRING leg, so A's RESOLVED event is dropped too.
        let events = query_incident_stream(&pool, &params).await.unwrap();
        let got: Vec<String> = events
            .iter()
            .map(|e| format!("{}:{}", e.status, e.alertname))
            .collect();
        assert_eq!(got, ["FIRING:B", "FIRING:A"]);
    }

    fn params(pairs: &[(&str, &str)]) -> HashMap<String, Vec<String>> {
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for (k, v) in pairs {
            map.entry(k.to_string()).or_default().push(v.to_string());
        }
        map
    }

    #[tokio::test]
    async fn test_active_filters_only_firing_and_match_attrs() {
        let pool = init_db("sqlite::memory:").await.unwrap();
        with_labels(
            &pool,
            "fp_a",
            "A",
            100,
            serde_json::json!({"job": "node"}),
            None,
        )
        .await;
        with_labels(
            &pool,
            "fp_b",
            "B",
            200,
            serde_json::json!({"job": "blackbox", "env": "prod"}),
            Some(serde_json::json!({"summary": "x"})),
        )
        .await;
        resolved(&pool, "fp_c", "C", 50, 60).await;

        let names = |rows: Vec<IncidentResponseItem>| -> Vec<String> {
            rows.into_iter().map(|r| r.alertname).collect()
        };
        // No filter: only FIRING rows, newest first.
        let all = query_active_incidents(&pool, &HashMap::new())
            .await
            .unwrap();
        assert_eq!(names(all), ["B", "A"]);
        // Attribute, negation, label, and annotation filters.
        let job = query_active_incidents(&pool, &params(&[("alertname", "A")]))
            .await
            .unwrap();
        assert_eq!(names(job), ["A"]);
        let not_job = query_active_incidents(&pool, &params(&[("alertname", "!A")]))
            .await
            .unwrap();
        assert_eq!(names(not_job), ["B"]);
        let env = query_active_incidents(&pool, &params(&[("label.env", "prod")]))
            .await
            .unwrap();
        assert_eq!(names(env), ["B"]);
        let ann = query_active_incidents(&pool, &params(&[("annotation.summary", "x")]))
            .await
            .unwrap();
        assert_eq!(names(ann), ["B"]);
        // A RESOLVED state filter cannot match anything on the active list.
        let resolved_only = query_active_incidents(&pool, &params(&[("state", "RESOLVED")]))
            .await
            .unwrap();
        assert!(resolved_only.is_empty());
    }

    #[tokio::test]
    async fn test_filter_edge_cases_grouped() {
        let pool = init_db("sqlite::memory:").await.unwrap();
        // (fingerprint, job, env label or None)
        for (fp, job, env) in [
            ("fp_node", "node", Some("prod")),
            ("fp_bb", "blackbox", Some("dev")),
            ("fp_other", "other", None),
        ] {
            let labels = match env {
                Some(e) => serde_json::json!({ "env": e }),
                None => serde_json::json!({}),
            };
            let mut conn = pool.acquire().await.unwrap();
            upsert_firing_incident(
                &mut conn,
                fp,
                fp,
                "host",
                job,
                100,
                &serde_json::to_string(&labels).unwrap(),
                None,
            )
            .await
            .unwrap();
        }

        // Repeated positive values are OR (IN), like job=a&job=b; a positive and its own
        // negation cannot both hold.
        let both = count_incidents(&pool, &params(&[("state", "FIRING"), ("state", "FIRING")]))
            .await
            .unwrap();
        assert_eq!(both, 3);
        let contradiction =
            count_incidents(&pool, &params(&[("state", "FIRING"), ("state", "!FIRING")]))
                .await
                .unwrap();
        assert_eq!(contradiction, 0);

        // Negated label keeps rows where the label is missing (NULL-inclusive).
        let not_prod = query_incident_history(&pool, &params(&[("label.env", "!prod")]), 1000)
            .await
            .unwrap();
        let mut got: Vec<&str> = not_prod.iter().map(|i| i.fingerprint.as_str()).collect();
        got.sort();
        assert_eq!(got, ["fp_bb", "fp_other"]);

        // Negated OR excludes both values at once.
        let not_two = query_incident_history(&pool, &params(&[("job", "!node|blackbox")]), 1000)
            .await
            .unwrap();
        assert_eq!(not_two.len(), 1);
        assert_eq!(not_two[0].fingerprint, "fp_other");
    }

    #[tokio::test]
    async fn test_filter_edge_cases_stream() {
        let pool = init_db("sqlite::memory:").await.unwrap();
        firing(&pool, "fp_a", "A", 100).await;
        resolved(&pool, "fp_a", "A", 100, 300).await;
        sqlx::query(
            "UPDATE alert_incidents SET resolved_by = 'RECONCILER' WHERE fingerprint = 'fp_a'",
        )
        .execute(&pool)
        .await
        .unwrap();

        // FIRING leg is dropped by any resolved_by filter, and state=FIRING leaves no RESOLVED leg.
        let none = query_incident_stream(
            &pool,
            &params(&[("state", "FIRING"), ("resolved_by", "RECONCILER")]),
        )
        .await
        .unwrap();
        assert!(none.is_empty());

        // Window bounds are inclusive and checked per leg: [100,100] is the FIRING event only.
        let at_start = query_incident_stream(&pool, &params(&[("from", "100"), ("to", "100")]))
            .await
            .unwrap();
        let got: Vec<String> = at_start
            .iter()
            .map(|e| format!("{}:{}", e.status, e.alertname))
            .collect();
        assert_eq!(got, ["FIRING:A"]);
        // [300,300] is the RESOLVED event only.
        let at_end = query_incident_stream(&pool, &params(&[("from", "300"), ("to", "300")]))
            .await
            .unwrap();
        let got: Vec<String> = at_end
            .iter()
            .map(|e| format!("{}:{}", e.status, e.alertname))
            .collect();
        assert_eq!(got, ["RESOLVED:A"]);
    }

    async fn with_labels(
        pool: &SqlitePool,
        fp: &str,
        alertname: &str,
        starts_at: i64,
        labels: serde_json::Value,
        annotations: Option<serde_json::Value>,
    ) {
        let mut conn = pool.acquire().await.unwrap();
        let labels_json = serde_json::to_string(&labels).unwrap();
        let annotations_json = annotations.map(|a| serde_json::to_string(&a).unwrap());
        upsert_firing_incident(
            &mut conn,
            fp,
            alertname,
            "host",
            "job",
            starts_at,
            &labels_json,
            annotations_json.as_deref(),
        )
        .await
        .unwrap();
    }

    fn now() -> i64 {
        Utc::now().timestamp()
    }

    #[tokio::test]
    async fn test_metadata_keys_columns_labels_annotations_and_limit() {
        let pool = init_db("sqlite::memory:").await.unwrap();
        let t = now();
        let mut labels = serde_json::json!({"env": "prod", "bad-key": "x"});
        for i in 0..205 {
            labels[format!("k{i}")] = serde_json::json!("v");
        }
        with_labels(
            &pool,
            "fp_meta",
            "Meta",
            t,
            labels,
            Some(serde_json::json!({"summary": "hi"})),
        )
        .await;

        let keys = get_metadata_keys(&pool, None, None, None).await.unwrap();
        assert_eq!(
            &keys[..5],
            &["alertname", "instance", "job", "state", "resolved_by"]
        );
        assert!(keys.contains(&"label.env".to_string()));
        assert!(keys.contains(&"annotation.summary".to_string()));
        assert!(
            !keys.contains(&"label.bad-key".to_string()),
            "invalid key leaked: {keys:?}"
        );
        // Per-source LIMIT 200 is applied before invalid keys are filtered out,
        // so `bad-key` can consume one of the 200 rows.
        let label_count = keys.iter().filter(|k| k.starts_with("label.")).count();
        assert!(
            (199..=200).contains(&label_count),
            "expected the 200-row source limit, got {label_count}"
        );
        assert_eq!(
            keys.iter().filter(|k| k.starts_with("annotation.")).count(),
            1
        );
    }

    #[tokio::test]
    async fn test_metadata_values_filter_escape_null_empty_order_and_limit() {
        let pool = init_db("sqlite::memory:").await.unwrap();
        let t = now();
        for (i, val) in ["50%", "a_b", "axb", "zeta", "alpha"].iter().enumerate() {
            with_labels(
                &pool,
                &format!("fp_{i}"),
                "V",
                t,
                serde_json::json!({"env": val, "empty": ""}),
                None,
            )
            .await;
        }
        // Migrated rows may hold non-string values; they must decode as text, not 500.
        with_labels(
            &pool,
            "fp_num",
            "V",
            t,
            serde_json::json!({"num": 42}),
            None,
        )
        .await;

        let all = get_metadata_values(&pool, "label.env", None, None, None, None, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(all, vec!["50%", "a_b", "alpha", "axb", "zeta"]);
        // Empty and missing values are dropped.
        let empty = get_metadata_values(&pool, "label.empty", None, None, None, None, None)
            .await
            .unwrap()
            .unwrap();
        assert!(empty.is_empty());

        // Literal % and _ are escaped, not wildcards.
        let pct = get_metadata_values(&pool, "label.env", Some("%"), None, None, None, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pct, vec!["50%"]);
        let underscore = get_metadata_values(&pool, "label.env", Some("_"), None, None, None, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(underscore, vec!["a_b"]);

        // limit clamp: 0 -> 1, 500 -> at most 200 (here all five).
        let one = get_metadata_values(&pool, "label.env", None, None, None, None, Some(0))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(one.len(), 1);
        let clamped = get_metadata_values(&pool, "label.env", None, None, None, None, Some(500))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(clamped.len(), 5);

        // Invalid key -> None (handler turns it into 400).
        assert!(
            get_metadata_values(&pool, "label.bad-key", None, None, None, None, None)
                .await
                .unwrap()
                .is_none()
        );

        let numeric = get_metadata_values(&pool, "label.num", None, None, None, None, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(numeric, vec!["42"]);
    }

    #[tokio::test]
    async fn test_metadata_firing_ignores_window_and_uses_partial_index() {
        let pool = init_db("sqlite::memory:").await.unwrap();
        let t = now();
        // Older than the default 7-day window but still FIRING.
        with_labels(
            &pool,
            "fp_old",
            "Old",
            t - 8 * 24 * 60 * 60,
            serde_json::json!({"alertname": "Old"}),
            None,
        )
        .await;

        let windowed = get_metadata_values(&pool, "alertname", None, None, None, None, None)
            .await
            .unwrap()
            .unwrap();
        assert!(
            windowed.is_empty(),
            "old firing leaked into window: {windowed:?}"
        );

        let firing =
            get_metadata_values(&pool, "alertname", None, Some("FIRING"), None, None, None)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(firing, vec!["Old"]);

        // from > to -> empty, not an error.
        let inverted =
            get_metadata_values(&pool, "alertname", None, None, Some(t), Some(t - 100), None)
                .await
                .unwrap()
                .unwrap();
        assert!(inverted.is_empty());

        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN SELECT DISTINCT j.key \
             FROM alert_incidents, json_each(alert_incidents.labels_json) AS j \
             WHERE state = 'FIRING' ORDER BY j.key LIMIT 200",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(
            plan.iter()
                .any(|r| r.3.contains("idx_incidents_active_unique")),
            "FIRING metadata plan does not use the partial index: {plan:?}"
        );
    }

    #[tokio::test]
    async fn test_user_version_mismatch_fails_fast() {
        let path = std::env::temp_dir().join(format!("amlog_test_{}.db", std::process::id()));
        let url = format!("sqlite://{}?mode=rwc", path.display());
        let pool = init_db(&url).await.unwrap();
        sqlx::query("PRAGMA user_version = 99")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let Err(e) = init_db(&url).await else {
            panic!("mismatched version must fail");
        };
        let err = e.to_string();
        assert!(
            err.contains("scripts/migrate_from_promlens.py"),
            "unexpected error: {err}"
        );
        let _ = std::fs::remove_file(&path);
    }
}
