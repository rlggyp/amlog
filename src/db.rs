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
             Run scripts/migrate.py before starting amlog."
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
) -> Result<Vec<IncidentResponseItem>, sqlx::Error> {
    let now = Utc::now().timestamp();
    let rows = sqlx::query_as::<_, IncidentRecord>(
        "SELECT * FROM alert_incidents WHERE state = 'FIRING' ORDER BY starts_at DESC",
    )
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
    let mut is_negation = false;
    let mut clean_values = Vec::new();

    for raw in raw_values {
        let (neg, s) = if let Some(stripped) = raw.strip_prefix('!') {
            (true, stripped)
        } else {
            (false, raw.as_str())
        };

        if neg {
            is_negation = true;
        }

        // Support '|' splitting when passed in a single param for backward compatibility
        if raw_values.len() == 1 && s.contains('|') {
            for part in s.split('|').map(|p| p.trim()).filter(|p| !p.is_empty()) {
                clean_values.push(part);
            }
        } else if !s.trim().is_empty() {
            clean_values.push(s.trim());
        }
    }

    if clean_values.is_empty() {
        return;
    }

    if clean_values.len() > 1 {
        if is_negation {
            qb.push(" AND (").push(col_expr).push(" NOT IN (");
        } else {
            qb.push(" AND ").push(col_expr).push(" IN (");
        }
        let mut sep = qb.separated(", ");
        for v in clean_values {
            sep.push_bind(v);
        }
        if is_negation {
            qb.push(") OR ").push(col_expr).push(" IS NULL)");
        } else {
            qb.push(")");
        }
    } else {
        let val = clean_values[0];
        if is_negation {
            qb.push(" AND (")
                .push(col_expr)
                .push(" != ")
                .push_bind(val)
                .push(" OR ")
                .push(col_expr)
                .push(" IS NULL)");
        } else {
            qb.push(" AND ").push(col_expr).push(" = ").push_bind(val);
        }
    }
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
) -> Result<Vec<IncidentResponseItem>, sqlx::Error> {
    let mut qb = sqlx::QueryBuilder::new("SELECT * FROM alert_incidents WHERE 1=1");
    apply_incident_filters(&mut qb, params);

    let limit = param_i64(params, "limit").unwrap_or(1000).clamp(1, 1000);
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

/// Stream view: one FIRING event per incident (at starts_at) and one RESOLVED event (at ends_at),
/// windowed per event and paginated in SQL.
pub async fn query_incident_stream(
    pool: &SqlitePool,
    params: &HashMap<String, Vec<String>>,
) -> Result<Vec<IncidentStreamItem>, sqlx::Error> {
    let (from, to) = (param_i64(params, "from"), param_i64(params, "to"));
    let limit = param_i64(params, "limit").unwrap_or(1000).clamp(1, 1000);
    let offset = param_i64(params, "offset").unwrap_or(0).max(0);

    let mut qb = sqlx::QueryBuilder::new(
        "SELECT id, fingerprint, alertname, instance, job, 'FIRING' AS status, starts_at AS ts, \
         NULL AS duration_seconds, NULL AS resolved_by, labels_json, annotations_json, 1 AS type_rank \
         FROM alert_incidents WHERE 1=1",
    );
    apply_attr_filters(&mut qb, params);
    push_range(&mut qb, "starts_at", from, to);

    qb.push(
        " UNION ALL SELECT id, fingerprint, alertname, instance, job, 'RESOLVED' AS status, ends_at AS ts, \
         duration_seconds, resolved_by, labels_json, annotations_json, 0 AS type_rank \
         FROM alert_incidents WHERE ends_at IS NOT NULL",
    );
    apply_attr_filters(&mut qb, params);
    push_range(&mut qb, "ends_at", from, to);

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

        let active = query_active_incidents(&pool).await.unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].fingerprint, "fp_test_1");
        assert_eq!(active[0].state, "FIRING");

        // 2. Resolve incident via webhook with clock skew simulation (ends_at < starts_at)
        resolved(&pool, "fp_test_1", "TestAlert", 1000, 990).await;

        let active_after = query_active_incidents(&pool).await.unwrap();
        assert_eq!(active_after.len(), 0);

        let mut params = HashMap::new();
        params.insert("state".to_string(), vec!["RESOLVED".to_string()]);
        let history = query_incident_history(&pool, &params).await.unwrap();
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
        let or_history = query_incident_history(&pool, &or_params).await.unwrap();
        assert_eq!(or_history.len(), 2);
        let or_count = count_incidents(&pool, &or_params).await.unwrap();
        assert_eq!(or_count, 2);

        // Negation on state: !RESOLVED -> should only return FIRING incident
        let mut not_params = HashMap::new();
        not_params.insert("state".to_string(), vec!["!RESOLVED".to_string()]);
        let not_history = query_incident_history(&pool, &not_params).await.unwrap();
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

        let all = query_incident_history(&pool, &HashMap::new())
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

        let active = query_active_incidents(&pool).await.unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].starts_at, 2000);

        let all = query_incident_history(&pool, &HashMap::new())
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
        let old = all.iter().find(|i| i.starts_at == 1000).unwrap();
        assert_eq!(old.state, "RESOLVED");
        assert_eq!(old.ends_at, Some(2000));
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
            err.contains("scripts/migrate.py"),
            "unexpected error: {err}"
        );
        let _ = std::fs::remove_file(&path);
    }
}
