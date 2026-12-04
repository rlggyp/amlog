use prometheus_client::encoding::text::encode;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;

pub const OPENMETRICS_CONTENT_TYPE: &str =
    "application/openmetrics-text; version=1.0.0; charset=utf-8";

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct CodeLabels {
    pub code: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct ActionLabels {
    pub action: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct StatusLabels {
    pub status: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct StateLabels {
    pub state: String,
}

pub struct Metrics {
    registry: Registry,
    pub webhook_requests: Family<CodeLabels, Counter>,
    pub webhook_alerts_processed: Family<ActionLabels, Counter>,
    pub reconciler_sweeps: Family<StatusLabels, Counter>,
    pub reconciler_zombies_resolved: Counter,
    pub reconciler_last_success: Gauge,
    pub incidents: Family<StateLabels, Gauge>,
}

impl Default for Metrics {
    fn default() -> Self {
        let mut m = Metrics {
            registry: Registry::default(),
            webhook_requests: Family::default(),
            webhook_alerts_processed: Family::default(),
            reconciler_sweeps: Family::default(),
            reconciler_zombies_resolved: Counter::default(),
            reconciler_last_success: Gauge::default(),
            incidents: Family::default(),
        };
        let r = &mut m.registry;
        r.register(
            "amlog_webhook_requests",
            "Webhook requests by HTTP status code",
            m.webhook_requests.clone(),
        );
        r.register(
            "amlog_webhook_alerts_processed",
            "Alerts processed from webhook payloads, by action",
            m.webhook_alerts_processed.clone(),
        );
        r.register(
            "amlog_reconciler_sweeps",
            "Reconciler sweeps by status",
            m.reconciler_sweeps.clone(),
        );
        r.register(
            "amlog_reconciler_zombies_resolved",
            "Stale FIRING incidents resolved by the reconciler",
            m.reconciler_zombies_resolved.clone(),
        );
        r.register(
            "amlog_reconciler_last_success_timestamp_seconds",
            "Unix time of the last successful reconciler sweep",
            m.reconciler_last_success.clone(),
        );
        r.register(
            "amlog_incidents",
            "Incidents in the database by state",
            m.incidents.clone(),
        );
        m
    }
}

impl Metrics {
    pub fn encode(&self) -> Result<String, std::fmt::Error> {
        let mut out = String::new();
        encode(&mut out, &self.registry)?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_no_double_total() {
        let m = Metrics::default();
        m.webhook_requests
            .get_or_create(&CodeLabels { code: "200".into() })
            .inc();
        let out = m.encode().unwrap();
        assert!(!out.contains("_total_total"), "{out}");
        assert!(
            out.contains("amlog_webhook_requests_total{code=\"200\"} 1"),
            "{out}"
        );
    }
}
