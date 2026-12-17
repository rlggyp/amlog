mod config;
mod db;
mod error;
mod handlers;
mod metrics;
mod models;
mod reconciler;
mod utils;
mod web;

use axum::{
    extract::DefaultBodyLimit,
    middleware,
    routing::{get, post},
    Router,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::signal;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use crate::config::{AppConfig, DEFAULT_SERVER_PORT};
use crate::handlers::{
    api_auth_middleware, count_incidents, export_incidents_csv, get_active_incidents,
    get_incident_history, get_metadata_keys_handler, get_metadata_values_handler, healthz,
    metrics_handler, webhook_auth_middleware, webhook_handler, webhook_metrics_middleware,
    AppState,
};
use crate::metrics::Metrics;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().any(|a| a == "--healthcheck") {
        std::process::exit(healthcheck().await);
    }

    let config = Arc::new(AppConfig::from_env().map_err(|e| format!("Config error: {}", e))?);

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,amlog=debug".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    // Unset or empty token means that route accepts unauthenticated requests. Allowed, but say so.
    if config.webhook_auth_token_hash.is_none() {
        tracing::warn!(
            "WEBHOOK_AUTH_TOKEN is unset or empty: /api/webhook accepts unauthenticated requests"
        );
    }
    if config.api_auth_token_hash.is_none() {
        tracing::warn!("API_AUTH_TOKEN is unset or empty: /api/incidents/*, /api/metadata/*, and /metrics are unauthenticated");
    }

    tracing::info!("Initializing SQLite database connection pool...");
    let pool = db::init_db(&config.database_url).await?;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    let metrics = Arc::new(Metrics::default());

    // Detached: the reconciler supervises itself and never takes the HTTP server down.
    tokio::spawn(reconciler::start_reconciler(
        pool.clone(),
        config.clone(),
        client.clone(),
        metrics.clone(),
    ));

    let app_state = AppState {
        pool: pool.clone(),
        config: config.clone(),
        metrics: metrics.clone(),
    };

    let app = build_router(app_state);

    let bind_addr = format!("{}:{}", config.server_host, config.server_port);
    let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
    tracing::info!("amlog server listening on http://{}", bind_addr);

    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        tracing::error!("HTTP server error: {}", e);
    }

    tracing::info!("Closing database connection pool...");
    pool.close().await;
    tracing::info!("amlog server shut down gracefully.");

    Ok(())
}

/// Full HTTP surface. Kept separate from main() so tests can serve it on an ephemeral port.
pub fn build_router(app_state: AppState) -> Router {
    let webhook_router = Router::new()
        .route("/api/webhook", post(webhook_handler))
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            webhook_auth_middleware,
        ))
        // Outermost layer, so 401s from the auth layer are counted too.
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            webhook_metrics_middleware,
        ));

    let api_router = Router::new()
        .route("/api/incidents/active", get(get_active_incidents))
        .route("/api/incidents/count", get(count_incidents))
        .route("/api/incidents/history", get(get_incident_history))
        .route("/api/incidents/export/csv", get(export_incidents_csv))
        .route("/api/metadata/keys", get(get_metadata_keys_handler))
        .route("/api/metadata/values", get(get_metadata_values_handler))
        .route("/metrics", get(metrics_handler))
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            api_auth_middleware,
        ));

    Router::new()
        .route("/healthz", get(healthz))
        .route("/", get(web::index))
        .route("/assets/{*path}", get(web::asset))
        .merge(api_router)
        .merge(webhook_router)
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .with_state(app_state)
}

/// Container healthcheck: the distroless image has no curl/wget. Exit code 0 on 200, else 1.
async fn healthcheck() -> i32 {
    let port = std::env::var("SERVER_PORT")
        .ok()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(DEFAULT_SERVER_PORT);
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
    else {
        return 1;
    };
    let ok = client
        .get(format!("http://127.0.0.1:{port}/healthz"))
        .send()
        .await
        .is_ok_and(|r| r.status().is_success());
    if ok {
        0
    } else {
        1
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {
            tracing::info!("Received SIGINT signal, initiating graceful shutdown");
        },
        _ = terminate => {
            tracing::info!("Received SIGTERM signal, initiating graceful shutdown");
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::init_db;
    use serde_json::json;
    use std::collections::HashMap;

    async fn spawn_app(vars: &[(&str, &str)]) -> String {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let config = AppConfig::from_lookup(|k| {
            map.get(k).cloned().or_else(|| match k {
                "DATABASE_URL" => Some("sqlite::memory:".to_string()),
                "ALERTMANAGER_URL" => Some("http://127.0.0.1:9".to_string()),
                _ => None,
            })
        })
        .unwrap();
        let pool = init_db(&config.database_url).await.unwrap();
        let app = build_router(AppState {
            pool,
            config: Arc::new(config),
            metrics: Arc::new(Metrics::default()),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn test_csv_export_keeps_all_rows_without_truncation_header() {
        let url = spawn_app(&[]).await;
        let c = reqwest::Client::new();
        let alerts: Vec<_> = (0..1001)
            .map(|i| {
                json!({
                    "status": "firing",
                    "labels": { "alertname": "Csv", "instance": format!("h{i}"), "job": "j" },
                    "annotations": {},
                    "startsAt": "2026-01-01T00:00:00Z"
                })
            })
            .collect();
        let body = json!({ "status": "firing", "alerts": alerts });
        assert_eq!(
            status(c.post(format!("{url}/api/webhook")).json(&body)).await,
            200
        );

        let res = c
            .get(format!("{url}/api/incidents/export/csv"))
            .send()
            .await
            .unwrap();
        assert!(res.headers().get("x-truncated").is_none());
        // 1 header line + 1001 data lines
        assert_eq!(res.text().await.unwrap().lines().count(), 1002);
    }

    async fn status(req: reqwest::RequestBuilder) -> u16 {
        req.send().await.unwrap().status().as_u16()
    }

    #[tokio::test]
    async fn test_api_token_gates_incident_routes_only() {
        let url = spawn_app(&[("API_AUTH_TOKEN", "api-secret")]).await;
        let c = reqwest::Client::new();
        let active = format!("{url}/api/incidents/active");
        assert_eq!(status(c.get(&active)).await, 401);
        assert_eq!(status(c.get(&active).bearer_auth("wrong")).await, 401);
        assert_eq!(status(c.get(&active).bearer_auth("api-secret")).await, 200);
        assert_eq!(status(c.get(format!("{url}/healthz"))).await, 200);
        // WEBHOOK_AUTH_TOKEN unset: webhook stays open
        let body = json!({ "status": "firing", "alerts": [] });
        assert_eq!(
            status(c.post(format!("{url}/api/webhook")).json(&body)).await,
            200
        );
    }

    #[tokio::test]
    async fn test_metadata_routes_require_api_token() {
        let url = spawn_app(&[("API_AUTH_TOKEN", "api-secret")]).await;
        let c = reqwest::Client::new();
        for path in ["/api/metadata/keys", "/api/metadata/values?key=alertname"] {
            let req = format!("{url}{path}");
            assert_eq!(status(c.get(&req)).await, 401, "{path}");
            assert_eq!(
                status(c.get(&req).bearer_auth("wrong")).await,
                401,
                "{path}"
            );
            assert_eq!(
                status(c.get(&req).bearer_auth("api-secret")).await,
                200,
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn test_metadata_rejects_invalid_params() {
        let url = spawn_app(&[]).await;
        let c = reqwest::Client::new();
        let cases = [
            "/api/metadata/values?key=label.bad-key",
            "/api/metadata/values?key=not_a_key",
            "/api/metadata/keys?state=BROKEN",
            "/api/metadata/values?key=alertname&state=BROKEN",
            "/api/metadata/keys?from=nope",
            "/api/metadata/values?key=alertname&to=1.5",
            "/api/metadata/values?key=alertname&limit=abc",
        ];
        for path in cases {
            assert_eq!(status(c.get(format!("{url}{path}"))).await, 400, "{path}");
        }
        let ok = c
            .get(format!("{url}/api/metadata/values?key=alertname"))
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status().as_u16(), 200);
        let body: serde_json::Value = ok.json().await.unwrap();
        assert_eq!(body["values"], json!([]));
    }

    #[tokio::test]
    async fn test_static_web_routes_are_open_and_bounded() {
        let url = spawn_app(&[("API_AUTH_TOKEN", "api-secret")]).await;
        let c = reqwest::Client::new();

        let index = c.get(format!("{url}/")).send().await.unwrap();
        assert_eq!(index.status().as_u16(), 200);
        assert_eq!(index.headers()["content-type"], "text/html; charset=utf-8");
        assert_eq!(index.headers()["cache-control"], "no-cache");
        assert_eq!(
            index.headers()["content-security-policy"],
            "default-src 'self'"
        );

        let assets: Vec<String> = web::asset_paths()
            .into_iter()
            .filter(|p| p.starts_with("assets/"))
            .collect();
        assert!(!assets.is_empty(), "embedded web build has no assets");
        for path in assets {
            let res = c.get(format!("{url}/{path}")).send().await.unwrap();
            assert_eq!(res.status().as_u16(), 200, "{path}");
            if path.ends_with(".js") {
                assert_eq!(res.headers()["content-type"], "text/javascript; charset=utf-8", "{path}");
            } else if path.ends_with(".css") {
                assert_eq!(res.headers()["content-type"], "text/css; charset=utf-8", "{path}");
            }
            assert_eq!(res.headers()["cache-control"], "no-cache", "{path}");
            assert_eq!(
                res.headers()["content-security-policy"],
                "default-src 'self'",
                "{path}"
            );
        }

        assert_eq!(status(c.get(format!("{url}/assets/unknown.js"))).await, 404);
    }

    #[tokio::test]
    async fn test_webhook_token_gates_webhook_only() {
        let url = spawn_app(&[
            ("WEBHOOK_AUTH_TOKEN", "hook-secret"),
            ("API_AUTH_TOKEN", "api-secret"),
        ])
        .await;
        let c = reqwest::Client::new();
        let hook = format!("{url}/api/webhook");
        let body = json!({ "status": "firing", "alerts": [] });
        assert_eq!(status(c.post(&hook).json(&body)).await, 401);
        assert_eq!(
            status(c.post(&hook).bearer_auth("api-secret").json(&body)).await,
            401
        );
        assert_eq!(
            status(c.post(&hook).bearer_auth("hook-secret").json(&body)).await,
            200
        );
        // The webhook token does not open the read API
        assert_eq!(
            status(
                c.get(format!("{url}/api/incidents/count"))
                    .bearer_auth("hook-secret")
            )
            .await,
            401
        );
    }

    async fn scrape(c: &reqwest::Client, url: &str, token: Option<&str>) -> reqwest::Response {
        let req = c.get(format!("{url}/metrics"));
        let req = match token {
            Some(t) => req.bearer_auth(t),
            None => req,
        };
        req.send().await.unwrap()
    }

    #[tokio::test]
    async fn test_metrics_requires_api_token() {
        let url = spawn_app(&[("API_AUTH_TOKEN", "api-secret")]).await;
        let c = reqwest::Client::new();
        assert_eq!(scrape(&c, &url, None).await.status().as_u16(), 401);
        let ok = scrape(&c, &url, Some("api-secret")).await;
        assert_eq!(ok.status().as_u16(), 200);
        assert_eq!(
            ok.headers()["content-type"],
            "application/openmetrics-text; version=1.0.0; charset=utf-8"
        );
    }

    #[tokio::test]
    async fn test_metrics_open_without_api_token() {
        let url = spawn_app(&[]).await;
        let c = reqwest::Client::new();
        assert_eq!(scrape(&c, &url, None).await.status().as_u16(), 200);
    }

    #[tokio::test]
    async fn test_webhook_updates_metrics() {
        let url = spawn_app(&[("WEBHOOK_AUTH_TOKEN", "hook-secret")]).await;
        let c = reqwest::Client::new();
        let body = json!({
            "status": "firing",
            "alerts": [{
                "status": "firing",
                "labels": { "alertname": "Metric", "instance": "h1", "job": "j" },
                "annotations": {},
                "startsAt": "2026-01-01T00:00:00Z"
            }]
        });
        assert_eq!(
            status(
                c.post(format!("{url}/api/webhook"))
                    .bearer_auth("hook-secret")
                    .json(&body)
            )
            .await,
            200
        );

        let text = scrape(&c, &url, None).await.text().await.unwrap();
        assert!(
            text.contains("amlog_webhook_requests_total{code=\"200\"} 1"),
            "{text}"
        );
        assert!(
            text.contains("amlog_webhook_alerts_processed_total{action=\"firing\"} 1"),
            "{text}"
        );
        assert!(
            text.contains("amlog_incidents{state=\"FIRING\"} 1"),
            "{text}"
        );
        assert!(text.ends_with("# EOF\n"), "{text}");
    }

    #[tokio::test]
    async fn test_webhook_bad_token_counted() {
        let url = spawn_app(&[("WEBHOOK_AUTH_TOKEN", "hook-secret")]).await;
        let c = reqwest::Client::new();
        let body = json!({ "status": "firing", "alerts": [] });
        assert_eq!(
            status(c.post(format!("{url}/api/webhook")).json(&body)).await,
            401
        );

        let text = scrape(&c, &url, None).await.text().await.unwrap();
        assert!(
            text.contains("amlog_webhook_requests_total{code=\"401\"} 1"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn test_webhook_all_alert_actions_and_resolved_gauge() {
        let url = spawn_app(&[("WEBHOOK_AUTH_TOKEN", "hook-secret")]).await;
        let c = reqwest::Client::new();
        let hook = format!("{url}/api/webhook");
        let alert = |status: &str, name: &str, starts: &str| {
            json!({
                "status": status,
                "labels": { "alertname": name, "instance": "h1", "job": "j" },
                "annotations": {},
                "startsAt": starts,
            })
        };
        // firing ok; firing with bad startsAt -> skipped; unknown status -> ignored
        let first = json!({ "status": "firing", "alerts": [
            alert("firing", "Ok", "2026-01-01T00:00:00Z"),
            alert("firing", "BadTime", "not-a-time"),
            alert("unknown", "Weird", "2026-01-01T00:00:00Z"),
        ]});
        // resolve the first alert (same startsAt, so it updates the same row)
        let second = json!({ "status": "resolved", "alerts": [
            alert("resolved", "Ok", "2026-01-01T00:00:00Z"),
        ]});
        for body in [&first, &second] {
            assert_eq!(
                status(c.post(&hook).bearer_auth("hook-secret").json(body)).await,
                200
            );
        }

        let text = scrape(&c, &url, None).await.text().await.unwrap();
        for line in [
            "amlog_webhook_alerts_processed_total{action=\"firing\"} 1",
            "amlog_webhook_alerts_processed_total{action=\"resolved\"} 1",
            "amlog_webhook_alerts_processed_total{action=\"skipped\"} 1",
            "amlog_webhook_alerts_processed_total{action=\"ignored\"} 1",
            "amlog_incidents{state=\"FIRING\"} 0",
            "amlog_incidents{state=\"RESOLVED\"} 1",
        ] {
            assert!(text.contains(line), "missing `{line}`:\n{text}");
        }
    }
}
