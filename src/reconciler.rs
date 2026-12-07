use crate::config::AppConfig;
use crate::db::{get_all_firing_fingerprints, resolve_zombie};
use crate::metrics::{Metrics, StatusLabels};
use crate::models::AlertmanagerAlertItem;
use crate::utils::fnv1a_label_fingerprint;
use chrono::Utc;
use sqlx::SqlitePool;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Runs the sweep loop forever. If it dies, restart it after an exponential backoff that
/// resets to 1s whenever a sweep has succeeded since the last restart.
pub async fn start_reconciler(
    pool: SqlitePool,
    config: Arc<AppConfig>,
    client: reqwest::Client,
    metrics: Arc<Metrics>,
) {
    // Wait 15 seconds on initial boot before the first sweep, giving Alertmanager time to be ready.
    tokio::time::sleep(Duration::from_secs(15)).await;

    let healthy = Arc::new(AtomicBool::new(false));
    let mut backoff_secs = 1u64;
    loop {
        let handle = tokio::spawn(sweep_loop(
            pool.clone(),
            config.clone(),
            client.clone(),
            healthy.clone(),
            metrics.clone(),
        ));
        match handle.await {
            Ok(()) => tracing::warn!("Reconciler loop ended unexpectedly; restarting"),
            Err(e) => tracing::error!("Reconciler crashed: {}; restarting in {}s", e, backoff_secs),
        }
        if healthy.swap(false, Ordering::Relaxed) {
            backoff_secs = 1;
        }
        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(300);
    }
}

async fn sweep_loop(
    pool: SqlitePool,
    config: Arc<AppConfig>,
    client: reqwest::Client,
    healthy: Arc<AtomicBool>,
    metrics: Arc<Metrics>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(config.reconcile_interval_secs));

    loop {
        interval.tick().await;
        match sweep_once(
            &pool,
            &client,
            &config.alertmanager_url,
            config.reconcile_grace_period_secs,
        )
        .await
        {
            Some(resolved) => {
                metrics
                    .reconciler_sweeps
                    .get_or_create(&StatusLabels {
                        status: "success".into(),
                    })
                    .inc();
                metrics.reconciler_zombies_resolved.inc_by(resolved);
                metrics.reconciler_last_success.set(Utc::now().timestamp());
                healthy.store(true, Ordering::Relaxed);
            }
            None => {
                metrics
                    .reconciler_sweeps
                    .get_or_create(&StatusLabels {
                        status: "error".into(),
                    })
                    .inc();
            }
        }
    }
}

/// Silenced and inhibited alerts are still firing, so they must stay in the active set.
fn alerts_url(base: &str) -> String {
    format!("{base}/api/v2/alerts?active=true&silenced=true&inhibited=true&unprocessed=true")
}

/// One reconcile sweep. Returns None when the sweep could not complete, else the number of zombies resolved.
pub async fn sweep_once(
    pool: &SqlitePool,
    client: &reqwest::Client,
    base_url: &str,
    grace_secs: u64,
) -> Option<u64> {
    let url = alerts_url(base_url);
    let resp = match client.get(&url).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(
                "Reconciler: failed to connect to Alertmanager at {}: {}",
                url,
                e
            );
            return None;
        }
    };

    if !resp.status().is_success() {
        tracing::warn!(
            "Reconciler: Alertmanager returned non-success status: {}",
            resp.status()
        );
        return None;
    }

    let alerts: Vec<AlertmanagerAlertItem> = match resp.json().await {
        Ok(data) => data,
        Err(e) => {
            tracing::warn!(
                "Reconciler: failed to parse Alertmanager alerts JSON: {}",
                e
            );
            return None;
        }
    };

    if !alerts.is_empty() {
        tracing::debug!(
            "[RECONCILER] Active alerts in Alertmanager: count={}",
            alerts.len()
        );
    }

    // 1. Collect active fingerprints, computed the same way as the webhook path
    let active_am_fps: HashSet<String> = alerts
        .iter()
        .map(|alert| fnv1a_label_fingerprint(&alert.labels))
        .collect();

    // 2. Zombie Sweeper: Compare database FIRING alerts against active Alertmanager fingerprints
    let db_firing = match get_all_firing_fingerprints(pool).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!("Reconciler: failed fetching firing alerts from DB: {}", e);
            return None;
        }
    };

    let now = Utc::now().timestamp();
    let mut resolved = 0u64;
    for (fp, last_seen_at, instance, alertname) in db_firing {
        // Guardrail: Skip recently updated alerts to avoid premature resolution
        if now.saturating_sub(last_seen_at) < grace_secs as i64 {
            continue;
        }

        // In DB as FIRING but no longer in Alertmanager's active list: mark as RESOLVED
        if !active_am_fps.contains(&fp) {
            match resolve_zombie(pool, &fp).await {
                Ok(n) => {
                    resolved += n;
                    tracing::info!(
                        fingerprint = %fp,
                        instance = %instance,
                        alertname = %alertname,
                        "Auto-resolved stale incident via Alertmanager reconciliation"
                    );
                }
                Err(e) => tracing::error!(
                    "Reconciler: error auto-resolving zombie alert {}: {}",
                    fp,
                    e
                ),
            }
        }
    }

    Some(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::db::{init_db, query_active_incidents, upsert_firing_incident};
    use axum::{routing::get, Json, Router};
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn test_alerts_url_keeps_silenced_and_inhibited_alerts() {
        let url = alerts_url("http://am:9093");
        assert_eq!(url, "http://am:9093/api/v2/alerts?active=true&silenced=true&inhibited=true&unprocessed=true");
        assert!(!url.contains("silenced=false") && !url.contains("inhibited=false"));
    }

    /// Mimics Alertmanager: silenced/inhibited alerts are only listed when both flags are requested.
    async fn mock_alertmanager(uri: axum::http::Uri) -> Json<serde_json::Value> {
        let q = uri.query().unwrap_or("");
        if q.contains("silenced=true") && q.contains("inhibited=true") {
            Json(json!([{ "labels": { "alertname": "Silenced", "instance": "h1", "job": "j" } }]))
        } else {
            Json(json!([]))
        }
    }

    #[tokio::test]
    async fn test_silenced_alert_stays_firing_and_gone_alert_resolves() {
        let app = Router::new().route("/api/v2/alerts", get(mock_alertmanager));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let am = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let pool = init_db("sqlite::memory:").await.unwrap();
        let labels = json!({ "alertname": "Silenced", "instance": "h1", "job": "j" });
        let labels_map: HashMap<String, String> = serde_json::from_value(labels.clone()).unwrap();
        let silenced_fp = fnv1a_label_fingerprint(&labels_map);
        {
            let mut conn = pool.acquire().await.unwrap();
            upsert_firing_incident(
                &mut conn,
                &silenced_fp,
                "Silenced",
                "h1",
                "j",
                1000,
                &labels.to_string(),
                None,
            )
            .await
            .unwrap();
            upsert_firing_incident(&mut conn, "gone_fp", "Gone", "h2", "j", 1000, "{}", None)
                .await
                .unwrap();
        }

        // grace 0 so the rows are eligible for the sweep
        assert_eq!(
            sweep_once(&pool, &reqwest::Client::new(), &am, 0).await,
            Some(1)
        );

        let active = query_active_incidents(&pool, &HashMap::new())
            .await
            .unwrap();
        assert_eq!(active.len(), 1, "only the silenced alert may remain FIRING");
        assert_eq!(active[0].fingerprint, silenced_fp);
    }

    /// Runs the real sweep loop (1s interval, grace 0) until `done` holds on the metrics, then stops it.
    async fn run_sweeps_until(
        pool: SqlitePool,
        am: &str,
        metrics: Arc<Metrics>,
        done: impl Fn(&Metrics) -> bool,
    ) {
        let config = Arc::new(
            AppConfig::from_lookup(|k| match k {
                "DATABASE_URL" => Some("sqlite::memory:".into()),
                "ALERTMANAGER_URL" => Some(am.into()),
                "RECONCILE_INTERVAL_SECS" => Some("1".into()),
                "RECONCILE_GRACE_PERIOD_SECS" => Some("0".into()),
                _ => None,
            })
            .unwrap(),
        );
        let handle = tokio::spawn(sweep_loop(
            pool,
            config,
            reqwest::Client::new(),
            Arc::new(AtomicBool::new(false)),
            metrics.clone(),
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !done(&metrics) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("sweep did not record metrics in time");
        handle.abort();
    }

    #[tokio::test]
    async fn test_reconciler_metrics_recorded() {
        let app = Router::new().route("/api/v2/alerts", get(mock_alertmanager));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let am = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // Successful sweep: one FIRING row that Alertmanager no longer lists -> one zombie.
        let pool = init_db("sqlite::memory:").await.unwrap();
        {
            let mut conn = pool.acquire().await.unwrap();
            upsert_firing_incident(&mut conn, "gone_fp", "Gone", "h2", "j", 1000, "{}", None)
                .await
                .unwrap();
        }
        let metrics = Arc::new(Metrics::default());
        run_sweeps_until(pool, &am, metrics.clone(), |m| {
            m.reconciler_last_success.get() > 0
        })
        .await;
        assert_eq!(metrics.reconciler_zombies_resolved.get(), 1);
        assert!(
            metrics
                .reconciler_sweeps
                .get_or_create(&StatusLabels {
                    status: "success".into()
                })
                .get()
                >= 1
        );

        // Failed sweep: Alertmanager unreachable -> error counter.
        let pool = init_db("sqlite::memory:").await.unwrap();
        let metrics = Arc::new(Metrics::default());
        run_sweeps_until(pool, "http://127.0.0.1:1", metrics.clone(), |m| {
            m.reconciler_sweeps
                .get_or_create(&StatusLabels {
                    status: "error".into(),
                })
                .get()
                >= 1
        })
        .await;
    }

    #[tokio::test]
    async fn test_sweep_unreachable_returns_none() {
        let pool = init_db("sqlite::memory:").await.unwrap();
        // Port 1 on localhost is closed, so the connect fails fast.
        assert_eq!(
            sweep_once(&pool, &reqwest::Client::new(), "http://127.0.0.1:1", 0).await,
            None
        );
    }
}
