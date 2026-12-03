use sha2::{Digest, Sha256};
use std::env;

pub const DEFAULT_SERVER_PORT: u16 = 12000;

fn sha256_of(token: Option<String>) -> Option<[u8; 32]> {
    token.map(|t| {
        let mut arr = [0u8; 32];
        arr.copy_from_slice(&Sha256::digest(t.as_bytes()));
        arr
    })
}

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub server_host: String,
    pub server_port: u16,
    pub database_url: String,
    pub alertmanager_url: String,
    pub reconcile_interval_secs: u64,
    pub reconcile_grace_period_secs: u64,
    /// Precomputed SHA256 hash of WEBHOOK_AUTH_TOKEN, for constant-time comparison
    pub webhook_auth_token_hash: Option<[u8; 32]>,
    /// Precomputed SHA256 hash of API_AUTH_TOKEN; None disables auth on /api/incidents/*
    pub api_auth_token_hash: Option<[u8; 32]>,
}

impl AppConfig {
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|k| env::var(k).ok())
    }

    /// Takes the variable source as a closure so tests never touch the process environment.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let token = |name: &str| {
            get(name)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };

        let server_host = get("SERVER_HOST").unwrap_or_else(|| "0.0.0.0".to_string());

        let server_port = get("SERVER_PORT")
            .unwrap_or_else(|| DEFAULT_SERVER_PORT.to_string())
            .parse::<u16>()
            .map_err(|_| "SERVER_PORT must be a valid u16 integer".to_string())?;

        let database_url = get("DATABASE_URL")
            .ok_or_else(|| "Missing required environment variable: DATABASE_URL".to_string())?;

        let alertmanager_url = get("ALERTMANAGER_URL")
            .or_else(|| get("ALERTMANAGER_HOST"))
            .ok_or_else(|| {
                "Missing required environment variable: ALERTMANAGER_URL (or ALERTMANAGER_HOST)"
                    .to_string()
            })?
            .trim_end_matches('/')
            .to_string();

        let reconcile_interval_secs = get("RECONCILE_INTERVAL_SECS")
            .unwrap_or_else(|| "60".to_string())
            .parse::<u64>()
            .map_err(|_| "RECONCILE_INTERVAL_SECS must be a valid u64 integer".to_string())?;

        let reconcile_grace_period_secs = get("RECONCILE_GRACE_PERIOD_SECS")
            .unwrap_or_else(|| "180".to_string())
            .parse::<u64>()
            .map_err(|_| "RECONCILE_GRACE_PERIOD_SECS must be a valid u64 integer".to_string())?;

        Ok(Self {
            server_host,
            server_port,
            database_url,
            alertmanager_url,
            reconcile_interval_secs,
            reconcile_grace_period_secs,
            webhook_auth_token_hash: sha256_of(token("WEBHOOK_AUTH_TOKEN")),
            api_auth_token_hash: sha256_of(token("API_AUTH_TOKEN")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(extra: &[(&str, &str)]) -> Result<AppConfig, String> {
        let mut vars: HashMap<String, String> = HashMap::from([
            ("DATABASE_URL".to_string(), "sqlite::memory:".to_string()),
            (
                "ALERTMANAGER_URL".to_string(),
                "http://am:9093/".to_string(),
            ),
        ]);
        for (k, v) in extra {
            vars.insert(k.to_string(), v.to_string());
        }
        AppConfig::from_lookup(|k| vars.get(k).cloned())
    }

    #[test]
    fn test_default_port_is_12000_and_url_is_trimmed() {
        let c = cfg(&[]).unwrap();
        assert_eq!(c.server_port, 12000);
        assert_eq!(c.alertmanager_url, "http://am:9093");
        assert!(cfg(&[("SERVER_PORT", "nope")]).is_err());
    }

    #[test]
    fn test_api_auth_token_is_hashed_trimmed_and_optional() {
        let expected: [u8; 32] = Sha256::digest(b"apisecret").as_slice().try_into().unwrap();
        assert_eq!(
            cfg(&[("API_AUTH_TOKEN", " apisecret ")])
                .unwrap()
                .api_auth_token_hash,
            Some(expected)
        );
        assert_eq!(
            cfg(&[("API_AUTH_TOKEN", "   ")])
                .unwrap()
                .api_auth_token_hash,
            None
        );
        let unset = cfg(&[]).unwrap();
        assert_eq!(unset.api_auth_token_hash, None);
        assert_eq!(unset.webhook_auth_token_hash, None);
    }
}
