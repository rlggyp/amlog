mod config;
mod db;
mod error;
mod handlers;
mod models;
mod reconciler;
mod utils;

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
    get_incident_history, healthz, webhook_auth_middleware, webhook_handler, AppState,
};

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

    tracing::info!("Initializing SQLite database connection pool...");
    let pool = db::init_db(&config.database_url).await?;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    // Detached: the reconciler supervises itself and never takes the HTTP server down.
    tokio::spawn(reconciler::start_reconciler(
        pool.clone(),
        config.clone(),
        client.clone(),
    ));

    let app_state = AppState {
        pool: pool.clone(),
        config: config.clone(),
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
        ));

    let api_router = Router::new()
        .route("/api/incidents/active", get(get_active_incidents))
        .route("/api/incidents/count", get(count_incidents))
        .route("/api/incidents/history", get(get_incident_history))
        .route("/api/incidents/export/csv", get(export_incidents_csv))
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            api_auth_middleware,
        ));

    Router::new()
        .route("/healthz", get(healthz))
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
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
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
}
