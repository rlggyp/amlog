use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Deserialize, Serialize)]
pub struct AlertmanagerWebhookPayload {
    pub status: String,
    #[serde(default)]
    pub alerts: Vec<WebhookAlert>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct WebhookAlert {
    pub status: String,
    pub labels: HashMap<String, String>,
    #[serde(default)]
    pub annotations: HashMap<String, String>,
    #[serde(rename = "startsAt")]
    pub starts_at: String,
    #[serde(rename = "endsAt", default)]
    pub ends_at: Option<String>,
    #[serde(default)]
    pub fingerprint: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AlertmanagerAlertItem {
    #[serde(default)]
    pub labels: HashMap<String, String>,
}

#[derive(Debug, sqlx::FromRow)]
pub struct IncidentRecord {
    pub id: i64,
    pub fingerprint: String,
    pub alertname: String,
    pub instance: String,
    pub job: String,
    pub state: String,
    pub starts_at: i64,
    pub ends_at: Option<i64>,
    pub duration_seconds: Option<i64>,
    pub last_seen_at: i64,
    pub resolved_by: Option<String>,
    pub labels_json: String,
    pub annotations_json: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
pub struct IncidentResponseItem {
    pub id: i64,
    pub fingerprint: String,
    pub alertname: String,
    pub instance: String,
    pub job: String,
    pub state: String,
    pub starts_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ends_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_duration_seconds: Option<i64>,
    pub last_seen_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
    pub labels: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Value>,
}

#[derive(Debug, Serialize)]
pub struct IncidentStreamItem {
    pub id: i64,
    pub fingerprint: String,
    pub alertname: String,
    pub instance: String,
    pub job: String,
    pub status: String,
    pub timestamp: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
    pub labels: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Value>,
}

/// One row of the SQL stream view (FIRING or RESOLVED event).
#[derive(Debug, sqlx::FromRow)]
pub struct StreamRow {
    pub id: i64,
    pub fingerprint: String,
    pub alertname: String,
    pub instance: String,
    pub job: String,
    pub status: String,
    pub ts: i64,
    pub duration_seconds: Option<i64>,
    pub resolved_by: Option<String>,
    pub labels_json: String,
    pub annotations_json: Option<String>,
}

impl StreamRow {
    pub fn into_item(self) -> IncidentStreamItem {
        let labels = serde_json::from_str::<Value>(&self.labels_json)
            .unwrap_or_else(|_| Value::Object(Default::default()));
        let annotations = self
            .annotations_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok());

        IncidentStreamItem {
            id: self.id,
            fingerprint: self.fingerprint,
            alertname: self.alertname,
            instance: self.instance,
            job: self.job,
            status: self.status,
            timestamp: self.ts,
            duration_seconds: self.duration_seconds,
            resolved_by: self.resolved_by,
            labels,
            annotations,
        }
    }
}

impl IncidentRecord {
    pub fn into_active_item(self, now: i64) -> IncidentResponseItem {
        let labels = serde_json::from_str::<Value>(&self.labels_json)
            .unwrap_or_else(|_| Value::Object(Default::default()));
        let annotations = self
            .annotations_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok());

        let current_duration = (now - self.starts_at).max(0);

        IncidentResponseItem {
            id: self.id,
            fingerprint: self.fingerprint,
            alertname: self.alertname,
            instance: self.instance,
            job: self.job,
            state: self.state,
            starts_at: self.starts_at,
            ends_at: None,
            duration_seconds: None,
            current_duration_seconds: Some(current_duration),
            last_seen_at: self.last_seen_at,
            resolved_by: None,
            labels,
            annotations,
        }
    }

    pub fn into_history_item(self) -> IncidentResponseItem {
        let labels = serde_json::from_str::<Value>(&self.labels_json)
            .unwrap_or_else(|_| Value::Object(Default::default()));
        let annotations = self
            .annotations_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok());

        IncidentResponseItem {
            id: self.id,
            fingerprint: self.fingerprint,
            alertname: self.alertname,
            instance: self.instance,
            job: self.job,
            state: self.state,
            starts_at: self.starts_at,
            ends_at: self.ends_at,
            duration_seconds: self.duration_seconds,
            current_duration_seconds: None,
            last_seen_at: self.last_seen_at,
            resolved_by: self.resolved_by,
            labels,
            annotations,
        }
    }
}
