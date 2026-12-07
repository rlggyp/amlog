use crate::config::AppConfig;
use crate::db::{
    count_incidents as count_incidents_db, count_incidents_by_state, get_metadata_keys,
    get_metadata_values, query_active_incidents, query_incident_history, query_incident_stream,
    resolve_incident_by_webhook, upsert_firing_incident,
};
use crate::error::AppError;
use crate::metrics::{ActionLabels, CodeLabels, Metrics, StateLabels, OPENMETRICS_CONTENT_TYPE};
use crate::models::AlertmanagerWebhookPayload;
use crate::utils::{
    escape_csv_cell, extract_alert_name, fnv1a_label_fingerprint, parse_rfc3339_to_epoch,
    verify_bearer_token,
};
use axum::{
    extract::{Query, Request, State},
    http::{header, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::json;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub config: Arc<AppConfig>,
    pub metrics: Arc<Metrics>,
}

pub async fn healthz(State(state): State<AppState>) -> Result<impl IntoResponse, AppError> {
    sqlx::query("SELECT 1")
        .execute(&state.pool)
        .await
        .map_err(AppError::Database)?;

    Ok((StatusCode::OK, Json(json!({ "status": "ok" }))))
}

pub async fn webhook_metrics_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let res = next.run(req).await;
    let code = res.status().as_u16().to_string();
    state
        .metrics
        .webhook_requests
        .get_or_create(&CodeLabels { code })
        .inc();
    res
}

pub async fn metrics_handler(
    State(state): State<AppState>,
) -> Result<impl IntoResponse, StatusCode> {
    let (firing, resolved) = count_incidents_by_state(&state.pool).await.map_err(|e| {
        tracing::error!("metrics: count incidents failed: {}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    state
        .metrics
        .incidents
        .get_or_create(&StateLabels {
            state: "FIRING".into(),
        })
        .set(firing);
    state
        .metrics
        .incidents
        .get_or_create(&StateLabels {
            state: "RESOLVED".into(),
        })
        .set(resolved);
    let body = state
        .metrics
        .encode()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(([(header::CONTENT_TYPE, OPENMETRICS_CONTENT_TYPE)], body))
}

#[derive(Clone, Copy)]
pub enum TokenScope {
    Webhook,
    Api,
}

pub async fn bearer_auth(
    scope: TokenScope,
    state: AppState,
    req: Request,
    next: Next,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let expected = match scope {
        TokenScope::Webhook => &state.config.webhook_auth_token_hash,
        TokenScope::Api => &state.config.api_auth_token_hash,
    };
    let Some(expected_hash) = expected else {
        return Ok(next.run(req).await);
    };

    let auth_header = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|val| val.to_str().ok());

    match auth_header {
        Some(header_val) if header_val.starts_with("Bearer ") => {
            let incoming_token = header_val.trim_start_matches("Bearer ").trim();
            if verify_bearer_token(incoming_token, expected_hash) {
                Ok(next.run(req).await)
            } else {
                Err((
                    StatusCode::UNAUTHORIZED,
                    Json(
                        json!({ "status": "error", "message": "Unauthorized: Invalid Bearer token" }),
                    ),
                ))
            }
        }
        _ => Err((
            StatusCode::UNAUTHORIZED,
            Json(
                json!({ "status": "error", "message": "Unauthorized: Missing Bearer token in Authorization header" }),
            ),
        )),
    }
}

pub async fn webhook_auth_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    bearer_auth(TokenScope::Webhook, state, req, next).await
}

pub async fn api_auth_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    bearer_auth(TokenScope::Api, state, req, next).await
}

pub async fn webhook_handler(
    State(state): State<AppState>,
    Json(payload): Json<AlertmanagerWebhookPayload>,
) -> Result<impl IntoResponse, AppError> {
    tracing::debug!(
        "[WEBHOOK DEBUG] Incoming payload: status='{}', alert_count={}",
        payload.status,
        payload.alerts.len()
    );

    // One transaction per payload: a failure mid-way rolls back, so Alertmanager's retry is clean.
    let mut tx = state.pool.begin().await?;
    // Counted locally and only recorded after commit, so a rolled-back retry is not double counted.
    let (mut firing, mut resolved, mut skipped, mut ignored) = (0u64, 0u64, 0u64, 0u64);
    for (idx, alert) in payload.alerts.iter().enumerate() {
        let alertname = extract_alert_name(&alert.labels);
        let instance = alert.labels.get("instance").cloned().unwrap_or_default();
        let job = alert.labels.get("job").cloned().unwrap_or_default();

        // Always compute FNV-1a from labels to stay consistent with reconciler.
        // AM v0.27 uses the same algorithm, but we don't rely on that assumption.
        let fp = fnv1a_label_fingerprint(&alert.labels);

        let starts_at = match parse_rfc3339_to_epoch(&alert.starts_at) {
            Ok(ts) => ts,
            Err(e) => {
                tracing::warn!(
                    alertname = %alertname,
                    raw_timestamp = %alert.starts_at,
                    "Skipping webhook alert with invalid starts_at: {:?}", e
                );
                skipped += 1;
                continue;
            }
        };

        let labels_json = serde_json::to_string(&alert.labels).unwrap_or_else(|_| "{}".to_string());
        let annotations_json = serde_json::to_string(&alert.annotations).ok();

        tracing::debug!(
            "[WEBHOOK DEBUG] Alert #{}: status='{}', alertname='{}', instance='{}', job='{}', fp='{}', labels={}",
            idx + 1,
            alert.status,
            alertname,
            instance,
            job,
            fp,
            labels_json
        );

        if alert.status.eq_ignore_ascii_case("firing") {
            upsert_firing_incident(
                &mut tx,
                &fp,
                &alertname,
                &instance,
                &job,
                starts_at,
                &labels_json,
                annotations_json.as_deref(),
            )
            .await?;
            firing += 1;
        } else if alert.status.eq_ignore_ascii_case("resolved") {
            let now = chrono::Utc::now().timestamp();
            let ends_at = match alert.ends_at.as_deref() {
                Some(ts) => match parse_rfc3339_to_epoch(ts) {
                    Ok(epoch) if epoch > 0 => epoch,
                    // epoch <= 0 is Alertmanager's zero time (0001-01-01): treat as absent
                    Ok(_) => now,
                    Err(e) => {
                        tracing::warn!(
                            alertname = %alertname,
                            raw_timestamp = %ts,
                            "Invalid ends_at timestamp, falling back to now: {:?}", e
                        );
                        now
                    }
                },
                None => now,
            };

            resolve_incident_by_webhook(
                &mut tx,
                &fp,
                &alertname,
                &instance,
                &job,
                starts_at,
                ends_at,
                &labels_json,
                annotations_json.as_deref(),
            )
            .await?;
            resolved += 1;
        } else {
            ignored += 1;
        }
    }

    tx.commit().await?;

    for (action, n) in [
        ("firing", firing),
        ("resolved", resolved),
        ("skipped", skipped),
        ("ignored", ignored),
    ] {
        state
            .metrics
            .webhook_alerts_processed
            .get_or_create(&ActionLabels {
                action: action.into(),
            })
            .inc_by(n);
    }

    Ok((
        StatusCode::OK,
        Json(json!({ "status": "success", "message": "Alerts processed" })),
    ))
}

pub async fn get_active_incidents(
    State(state): State<AppState>,
    Query(raw_params): Query<Vec<(String, String)>>,
) -> Result<impl IntoResponse, AppError> {
    let mut grouped_params: HashMap<String, Vec<String>> = HashMap::new();
    for (k, v) in raw_params {
        grouped_params.entry(k).or_default().push(v);
    }
    let incidents = query_active_incidents(&state.pool, &grouped_params).await?;
    let count = incidents.len();

    Ok(Json(json!({
        "status": "success",
        "count": count,
        "data": incidents
    })))
}

pub async fn count_incidents(
    State(state): State<AppState>,
    Query(raw_params): Query<Vec<(String, String)>>,
) -> Result<impl IntoResponse, AppError> {
    let mut grouped_params: HashMap<String, Vec<String>> = HashMap::new();
    for (k, v) in raw_params {
        grouped_params.entry(k).or_default().push(v);
    }

    let count = count_incidents_db(&state.pool, &grouped_params).await?;

    Ok(Json(json!({
        "status": "success",
        "count": count
    })))
}

pub async fn get_incident_history(
    State(state): State<AppState>,
    Query(raw_params): Query<Vec<(String, String)>>,
) -> Result<impl IntoResponse, AppError> {
    let mut grouped_params: HashMap<String, Vec<String>> = HashMap::new();
    for (k, v) in raw_params {
        grouped_params.entry(k).or_default().push(v);
    }

    let view = grouped_params
        .get("view")
        .and_then(|v| v.first())
        .map(|v| v.as_str())
        .unwrap_or("grouped");

    if view == "stream" {
        let events = query_incident_stream(&state.pool, &grouped_params).await?;
        return Ok(Json(json!({
            "status": "success",
            "count": events.len(),
            "data": events
        })));
    }

    if view != "grouped" {
        return Err(AppError::Validation(
            "Invalid view parameter. Allowed values: grouped, stream".to_string(),
        ));
    }

    let incidents = query_incident_history(&state.pool, &grouped_params, 1000).await?;
    let count = incidents.len();

    Ok(Json(json!({
        "status": "success",
        "count": count,
        "data": incidents
    })))
}

#[derive(Debug, Deserialize)]
pub struct MetadataKeysQuery {
    pub state: Option<String>,
    pub from: Option<i64>,
    pub to: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct MetadataValuesQuery {
    pub key: String,
    pub q: Option<String>,
    pub limit: Option<i64>,
    pub state: Option<String>,
    pub from: Option<i64>,
    pub to: Option<i64>,
}

fn validate_metadata_state(state: Option<&str>) -> Result<(), AppError> {
    match state {
        None | Some("FIRING") | Some("RESOLVED") => Ok(()),
        Some(other) => Err(AppError::Validation(format!(
            "Invalid state parameter: {other}. Allowed values: FIRING, RESOLVED"
        ))),
    }
}

pub async fn get_metadata_keys_handler(
    State(state): State<AppState>,
    Query(params): Query<MetadataKeysQuery>,
) -> Result<impl IntoResponse, AppError> {
    validate_metadata_state(params.state.as_deref())?;
    let keys =
        get_metadata_keys(&state.pool, params.state.as_deref(), params.from, params.to).await?;
    Ok(Json(json!({ "keys": keys })))
}

pub async fn get_metadata_values_handler(
    State(state): State<AppState>,
    Query(params): Query<MetadataValuesQuery>,
) -> Result<impl IntoResponse, AppError> {
    validate_metadata_state(params.state.as_deref())?;
    let values = get_metadata_values(
        &state.pool,
        &params.key,
        params.q.as_deref(),
        params.state.as_deref(),
        params.from,
        params.to,
        params.limit,
    )
    .await?
    .ok_or_else(|| AppError::Validation(format!("Invalid key parameter: {}", params.key)))?;
    Ok(Json(json!({ "key": params.key, "values": values })))
}

/// Export ceiling; a full export at this size is flagged with `X-Truncated: true`.
const EXPORT_MAX_ROWS: i64 = 100_000;

pub async fn export_incidents_csv(
    State(state): State<AppState>,
    Query(raw_params): Query<Vec<(String, String)>>,
) -> Result<impl IntoResponse, AppError> {
    let mut grouped_params: HashMap<String, Vec<String>> = HashMap::new();
    for (k, v) in raw_params {
        grouped_params.entry(k).or_default().push(v);
    }

    let custom_labels: Vec<String> = grouped_params
        .get("labels")
        .map(|vals| {
            vals.iter()
                .flat_map(|v| v.split(','))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let custom_annotations: Vec<String> = grouped_params
        .get("annotations")
        .map(|vals| {
            vals.iter()
                .flat_map(|v| v.split(','))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let incidents = query_incident_history(&state.pool, &grouped_params, EXPORT_MAX_ROWS).await?;
    let truncated = incidents.len() as i64 >= EXPORT_MAX_ROWS;

    let mut csv_output = String::new();

    let mut headers = vec![
        "id".to_string(),
        "fingerprint".to_string(),
        "alertname".to_string(),
        "instance".to_string(),
        "job".to_string(),
        "state".to_string(),
        "starts_at".to_string(),
        "ends_at".to_string(),
        "duration_seconds".to_string(),
        "resolved_by".to_string(),
    ];
    for l in &custom_labels {
        headers.push(l.clone());
    }
    for a in &custom_annotations {
        headers.push(a.clone());
    }

    csv_output.push_str(
        &headers
            .iter()
            .map(|h| escape_csv_cell(h))
            .collect::<Vec<_>>()
            .join(","),
    );
    csv_output.push('\n');

    for inc in &incidents {
        let mut row = Vec::with_capacity(headers.len());
        row.push(inc.id.to_string());
        row.push(escape_csv_cell(&inc.fingerprint));
        row.push(escape_csv_cell(&inc.alertname));
        row.push(escape_csv_cell(&inc.instance));
        row.push(escape_csv_cell(&inc.job));
        row.push(escape_csv_cell(&inc.state));
        row.push(inc.starts_at.to_string());
        row.push(inc.ends_at.map(|v| v.to_string()).unwrap_or_default());
        row.push(
            inc.duration_seconds
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        row.push(
            inc.resolved_by
                .as_deref()
                .map(escape_csv_cell)
                .unwrap_or_default(),
        );

        for label_key in &custom_labels {
            let val = inc
                .labels
                .get(label_key)
                .and_then(|v| {
                    if let Some(s) = v.as_str() {
                        Some(s.to_string())
                    } else if !v.is_null() {
                        Some(v.to_string())
                    } else {
                        None
                    }
                })
                .unwrap_or_default();
            row.push(escape_csv_cell(&val));
        }

        for ann_key in &custom_annotations {
            let val = inc
                .annotations
                .as_ref()
                .and_then(|anns| {
                    anns.get(ann_key).and_then(|v| {
                        if let Some(s) = v.as_str() {
                            Some(s.to_string())
                        } else if !v.is_null() {
                            Some(v.to_string())
                        } else {
                            None
                        }
                    })
                })
                .unwrap_or_default();
            row.push(escape_csv_cell(&val));
        }

        csv_output.push_str(&row.join(","));
        csv_output.push('\n');
    }

    let timestamp = chrono::Utc::now().timestamp();
    let content_disposition = format!(
        "attachment; filename=\"incidents_export_{}.csv\"",
        timestamp
    );

    let mut headers_map = axum::http::HeaderMap::new();
    headers_map.insert(
        header::CONTENT_TYPE,
        "text/csv; charset=utf-8".parse().unwrap(),
    );
    if let Ok(val) = content_disposition.parse() {
        headers_map.insert(header::CONTENT_DISPOSITION, val);
    }

    if truncated {
        headers_map.insert("x-truncated", "true".parse().unwrap());
    }
    Ok((headers_map, csv_output))
}
