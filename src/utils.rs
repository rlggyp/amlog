use crate::error::AppError;
use chrono::DateTime;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::hint::black_box;

pub fn extract_alert_name(labels: &HashMap<String, String>) -> String {
    labels
        .get("alertname")
        .cloned()
        .or_else(|| labels.get("alert").cloned())
        .unwrap_or_else(|| "UnknownAlert".to_string())
}

const FNV_OFFSET64: u64 = 14695981039346656037;
const FNV_PRIME64: u64 = 1099511628211;
const SEPARATOR_BYTE: u8 = 255;

/// Computes the official Prometheus/Alertmanager 64-bit FNV-1a fingerprint for a label set.
///
/// Rules:
/// 1. Sort label keys lexicographically.
/// 2. For each key-value pair:
///    - Hash key bytes, then SeparatorByte (0xFF)
///    - Hash value bytes, then SeparatorByte (0xFF)
/// 3. Returns a 16-character lowercase hex string (%016x).
pub fn fnv1a_label_fingerprint(labels: &HashMap<String, String>) -> String {
    let mut sorted_keys: Vec<&String> = labels.keys().collect();
    sorted_keys.sort();

    let mut h: u64 = FNV_OFFSET64;
    for k in sorted_keys {
        let v = &labels[k];
        for b in k.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(FNV_PRIME64);
        }
        h ^= SEPARATOR_BYTE as u64;
        h = h.wrapping_mul(FNV_PRIME64);

        for b in v.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(FNV_PRIME64);
        }
        h ^= SEPARATOR_BYTE as u64;
        h = h.wrapping_mul(FNV_PRIME64);
    }

    format!("{:016x}", h)
}

pub fn parse_rfc3339_to_epoch(ts: &str) -> Result<i64, AppError> {
    DateTime::parse_from_rfc3339(ts)
        .map(|dt| dt.timestamp())
        .map_err(|e| AppError::Validation(format!("Invalid RFC3339 timestamp '{}': {}", ts, e)))
}

pub fn verify_bearer_token(incoming: &str, expected_hash: &[u8; 32]) -> bool {
    let hash_incoming = Sha256::digest(incoming.as_bytes());

    let mut diff = 0u8;
    for (a, b) in hash_incoming.iter().zip(expected_hash.iter()) {
        diff |= a ^ b;
    }

    black_box(diff) == 0
}

pub fn escape_csv_cell(s: &str) -> String {
    // Neutralise spreadsheet formulas (CSV injection) by prefixing a quote.
    let s = if s.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{}", s)
    } else {
        s.to_string()
    };
    if s.contains(',') || s.contains('"') || s.contains('\n') || s.contains('\r') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use crate::utils::{
        extract_alert_name, fnv1a_label_fingerprint, parse_rfc3339_to_epoch, verify_bearer_token,
    };
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;

    #[test]
    fn test_fnv1a_label_fingerprint_matches_prometheus_reference() {
        let mut labels = HashMap::new();
        labels.insert("alertname".to_string(), "DeviceMonitoringDown".to_string());
        labels.insert("branch".to_string(), "Jakarta".to_string());
        labels.insert("instance".to_string(), "gw-jakarta.internal".to_string());
        labels.insert("job".to_string(), "branch_device".to_string());
        labels.insert("severity".to_string(), "critical".to_string());

        let fp = fnv1a_label_fingerprint(&labels);
        // Verified against real Alertmanager v0.27.0 output
        assert_eq!(fp, "0b131ea3dabe7435");
    }

    #[test]
    fn test_fnv1a_label_fingerprint_no_collision_on_empty_instance() {
        let mut labels1 = HashMap::new();
        labels1.insert("alert".to_string(), "UPS".to_string());
        labels1.insert("branch".to_string(), "Bandung".to_string());
        labels1.insert("identifier".to_string(), "01".to_string());

        let mut labels2 = HashMap::new();
        labels2.insert("alert".to_string(), "UPS".to_string());
        labels2.insert("branch".to_string(), "Surabaya".to_string());
        labels2.insert("identifier".to_string(), "02".to_string());

        let fp1 = fnv1a_label_fingerprint(&labels1);
        let fp2 = fnv1a_label_fingerprint(&labels2);

        assert_ne!(
            fp1, fp2,
            "Fingerprints MUST NOT collide across different branches!"
        );
    }

    #[test]
    fn test_extract_alert_name() {
        let mut labels = HashMap::new();
        labels.insert("alertname".to_string(), "HostDown".to_string());
        assert_eq!(extract_alert_name(&labels), "HostDown");

        let mut labels_fallback = HashMap::new();
        labels_fallback.insert("alert".to_string(), "DeviceDown".to_string());
        assert_eq!(extract_alert_name(&labels_fallback), "DeviceDown");

        let empty = HashMap::new();
        assert_eq!(extract_alert_name(&empty), "UnknownAlert");
    }

    #[test]
    fn test_parse_rfc3339_to_epoch() {
        let ts = "2026-11-10T00:00:00Z";
        let epoch = parse_rfc3339_to_epoch(ts).unwrap();
        assert_eq!(epoch, 1794268800);
    }

    #[test]
    fn test_verify_bearer_token() {
        let hash = |s: &str| -> [u8; 32] {
            let h = Sha256::digest(s.as_bytes());
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&h);
            arr
        };

        let h1 = hash("secret123");
        assert!(verify_bearer_token("secret123", &h1));
        assert!(!verify_bearer_token("secret_wrong", &h1));
        assert!(!verify_bearer_token("", &h1));
        assert!(!verify_bearer_token("secret12", &h1));

        let h_empty = hash("");
        assert!(!verify_bearer_token("secret123", &h_empty));
    }

    #[test]
    fn test_escape_csv_cell() {
        use super::escape_csv_cell;
        assert_eq!(escape_csv_cell("simple"), "simple");
        assert_eq!(escape_csv_cell("Jakarta, ID"), "\"Jakarta, ID\"");
        assert_eq!(
            escape_csv_cell("hello \"world\""),
            "\"hello \"\"world\"\"\""
        );
        assert_eq!(escape_csv_cell("line1\nline2"), "\"line1\nline2\"");
        assert_eq!(escape_csv_cell(""), "");
        assert_eq!(
            escape_csv_cell("=HYPERLINK(\"x\")"),
            "\"'=HYPERLINK(\"\"x\"\")\""
        );
        assert_eq!(escape_csv_cell("-1+2"), "'-1+2");
        assert_eq!(escape_csv_cell("@cmd"), "'@cmd");
    }
}
