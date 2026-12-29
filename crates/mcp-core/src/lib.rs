pub mod clarion;
pub mod colocation;
pub mod config;
pub mod error;
pub mod overdex;
pub mod overmind;
pub mod overplex;
pub mod overseer;
pub mod overwatch;
pub mod payments;
pub mod retry;
pub mod signals;
pub mod types;
pub mod url;

pub use clarion::ClarionClient;
pub use config::Config;
pub use error::{BackendError, MissingApiKey, Topup};
pub use overdex::OverdexClient;
pub use overmind::OvermindClient;
pub use overplex::OverplexClient;
pub use overseer::OverseerClient;
pub use overwatch::OverwatchClient;
pub use payments::PaymentsClient;
pub use retry::Retry;
pub use signals::{CreateEndpoint, ReplayWindow, SignalMode, SignalsClient};
pub use types::{
    CatalogFilter, DataAgentSpec, Datatypes, FitParams, ForecastParams, InstrumentFilter, SyncSpec,
};

use std::time::Duration;

use serde_json::{json, Value};

pub const NO_API_KEY: &str = "skipped: no API key";

#[derive(Clone)]
pub struct Platform {
    pub config: Config,
    pub overseer: OverseerClient,
    pub overwatch: OverwatchClient,
    pub overdex: OverdexClient,
    pub overmind: OvermindClient,
    pub clarion: ClarionClient,
    pub overplex: OverplexClient,
    pub payments: PaymentsClient,
    pub signals: SignalsClient,
}

impl Platform {
    pub fn from_env() -> Self {
        Self::new(Config::from_env())
    }

    pub fn new(config: Config) -> Self {
        let key = config.api_key.clone();
        Self {
            overseer: OverseerClient::new(&config.overseer_url, &key),
            overwatch: OverwatchClient::new(&config.overwatch_url),
            overdex: OverdexClient::new(&config.overdex_url, &key),
            overmind: OvermindClient::new(&config.overmind_url, &key),
            clarion: ClarionClient::new(&config.overseer_url, &key),
            overplex: OverplexClient::new(&config.overplex_url, &key),
            payments: PaymentsClient::new(&config.payments_url).with_token(&key),
            signals: SignalsClient::new(&config.signals_url, &key),
            config,
        }
    }

    pub fn with_api_key(&self, key: &str) -> Self {
        let mut config = self.config.clone();
        config.api_key = key.to_string();
        Self {
            overseer: self.overseer.with_token(key),
            overwatch: self.overwatch.clone(),
            overdex: self.overdex.with_token(key),
            overmind: self.overmind.with_token(key),
            clarion: self.clarion.with_token(key),
            overplex: self.overplex.with_token(key),
            payments: self.payments.with_token(key),
            signals: self.signals.with_token(key),
            config,
        }
    }

    pub fn has_api_key(&self) -> bool {
        !self.config.api_key.is_empty()
    }

    pub async fn swarm_quote(&self, members: u64, rounds_max: u64) -> Value {
        let catalog = match self.payments.catalog().await {
            Ok(catalog) => catalog,
            Err(error) => return payments::refusal(&error),
        };
        let Some(rate) = overmind::round_rate(&catalog) else {
            return json!({
                "ok": false,
                "error": format!("the catalog serves no action_rates.{}", overmind::ROUND_RATE),
            });
        };
        let balance = if self.has_api_key() {
            self.payments
                .account(&payments::AccountRead::Balance)
                .await
                .ok()
                .as_ref()
                .and_then(overmind::compute_balance)
        } else {
            None
        };
        overmind::quote(rate, members, rounds_max, balance)
    }

    pub async fn collector_health(&self, service_id: &str) -> anyhow::Result<Value> {
        self.overseer.service_health(service_id).await
    }

    pub async fn health(&self) -> Value {
        let key = self.has_api_key().then_some(self.config.api_key.as_str());
        let (overseer, api_key, overdex, overwatch, overplex) = tokio::join!(
            probe(&self.config.overseer_url, "/health", None),
            keyed_probe(&self.config.overseer_url, "/api/services", key),
            keyed_probe(&self.config.overdex_url, "/api/pricing", key),
            probe(&self.config.overwatch_url, "/api/collectors/catalog", None),
            keyed_probe(&self.config.overplex_url, "/api/colocation/venues", key),
        );
        json!({
            "overseer": overseer,
            "api_key": api_key,
            "overdex_server": overdex,
            "overwatch": overwatch,
            "overplex": overplex,
        })
    }
}

async fn keyed_probe(base: &str, path: &str, key: Option<&str>) -> String {
    match key {
        Some(key) => probe(base, path, Some(key)).await,
        None => NO_API_KEY.to_string(),
    }
}

async fn probe(base: &str, path: &str, key: Option<&str>) -> String {
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    let mut req = reqwest::Client::new()
        .get(&url)
        .timeout(Duration::from_secs(5));
    if let Some(key) = key {
        req = req.bearer_auth(key);
    }
    match req.send().await {
        Ok(r) if r.status().is_success() => "ok".to_string(),
        Ok(r) => format!("status {}", r.status().as_u16()),
        Err(e) => format!("error: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unreachable_platform(key: &str) -> Platform {
        Platform::new(Config::from_lookup(|name| match name {
            "AETELIER_URL" => Some("http://127.0.0.1:9".to_string()),
            "AETELIER_API_KEY" => Some(key.to_string()),
            _ => None,
        }))
    }

    #[test]
    fn a_caller_key_replaces_the_configured_key_without_touching_the_original() {
        let base = unreachable_platform("");
        let keyed = base.with_api_key("caller-key");
        assert!(!base.has_api_key());
        assert!(keyed.has_api_key());
        assert_eq!(keyed.config.api_key, "caller-key");
        assert_eq!(keyed.config.overseer_url, base.config.overseer_url);
    }

    #[test]
    fn signals_requests_go_to_the_signals_url_with_the_configured_or_the_callers_key() {
        let sent = |platform: &Platform| {
            let request = platform.signals.list_request().build().unwrap();
            let bearer = request.headers()[reqwest::header::AUTHORIZATION]
                .to_str()
                .unwrap()
                .to_string();
            (request.url().as_str().to_string(), bearer)
        };
        let url = format!("{}/v1/endpoints", config::DEFAULT_SIGNALS_URL);
        let stdio = unreachable_platform("configured-key");
        assert_eq!(sent(&stdio), (url.clone(), "Bearer configured-key".into()));
        assert_eq!(
            sent(&stdio.with_api_key("caller-key")),
            (url, "Bearer caller-key".into())
        );
    }

    #[test]
    fn payments_requests_are_built_without_the_configured_or_the_callers_key() {
        let stdio = unreachable_platform("configured-key");
        let hosted = stdio.with_api_key("caller-key");
        for platform in [&stdio, &hosted] {
            for (path, request) in [
                (payments::CATALOG_PATH, platform.payments.catalog_request()),
                (payments::STATUS_PATH, platform.payments.status_request()),
            ] {
                let request = request.build().unwrap();
                assert_eq!(request.url().as_str(), format!("http://127.0.0.1:9{path}"));
                assert!(request
                    .headers()
                    .get(reqwest::header::AUTHORIZATION)
                    .is_none());
                for value in request.headers().values() {
                    let value = value.to_str().unwrap_or_default();
                    assert!(!value.contains("configured-key") && !value.contains("caller-key"));
                }
            }
        }
    }

    #[test]
    fn account_reads_carry_the_callers_key_over_http_and_the_configured_key_over_stdio() {
        let bearer = |platform: &Platform| {
            platform
                .payments
                .account_request(&payments::AccountRead::Balance)
                .unwrap()
                .build()
                .unwrap()
                .headers()[reqwest::header::AUTHORIZATION]
                .to_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(
            bearer(&unreachable_platform("configured-key")),
            "Bearer configured-key"
        );
        assert_eq!(
            bearer(&unreachable_platform("").with_api_key("caller-key")),
            "Bearer caller-key"
        );
        assert_eq!(
            bearer(&unreachable_platform("configured-key").with_api_key("caller-key")),
            "Bearer caller-key"
        );
        let error = unreachable_platform("")
            .payments
            .account_request(&payments::AccountRead::Limits)
            .unwrap_err();
        assert!(error.is::<MissingApiKey>());
    }

    #[tokio::test]
    async fn health_without_a_key_skips_the_keyed_reads_and_reports_every_service() {
        let health = unreachable_platform("").health().await;
        for key in ["api_key", "overdex_server", "overplex"] {
            assert_eq!(health[key], NO_API_KEY, "{key}");
        }
        for key in ["overseer", "overwatch"] {
            assert!(
                health[key].as_str().is_some_and(|v| v.starts_with("error")),
                "{key}: {}",
                health[key]
            );
        }
    }

    #[tokio::test]
    async fn health_with_a_key_probes_the_keyed_reads() {
        let health = unreachable_platform("k").health().await;
        for key in ["api_key", "overdex_server", "overplex"] {
            assert!(
                health[key].as_str().is_some_and(|v| v.starts_with("error")),
                "{key}: {}",
                health[key]
            );
        }
    }
}
