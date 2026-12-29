use anyhow::{Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;

use crate::error::BackendError;
use crate::retry::Retry;
use crate::types::{CatalogFilter, DataAgentSpec, InstrumentFilter};
use crate::url::{id_seg, seg};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeployResponse {
    pub service_id: String,
    pub binding_id: String,
    pub gateway_url: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
struct DeployRequest<'a> {
    kind: &'a str,
    manifest_toml: &'a str,
    managed: bool,
}

fn deploy_request<'a>(
    spec: &DataAgentSpec,
    kind: &'a str,
    manifest_toml: &'a str,
) -> DeployRequest<'a> {
    DeployRequest {
        kind,
        manifest_toml,
        managed: spec.managed,
    }
}

#[derive(Debug, Serialize)]
struct CommandRequest<'a> {
    kind: &'a str,
}

#[derive(Clone)]
pub struct OverseerClient {
    base: String,
    token: String,
    http: reqwest::Client,
    retry: Retry,
}

impl OverseerClient {
    pub fn new(base: &str, token: &str) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
            http,
            retry: Retry::from_env(),
        }
    }

    pub async fn deploy(&self, spec: &DataAgentSpec, kind: &str) -> Result<DeployResponse> {
        let manifest = build_market_manifest(spec);
        let body = deploy_request(spec, kind, &manifest);
        self.send(self.http.post(self.url("/api/services")).json(&body), false)
            .await
    }

    pub async fn list_services(&self) -> Result<Value> {
        self.send(self.http.get(self.url("/api/services")), true)
            .await
    }

    pub async fn get_service(&self, service_id: &str) -> Result<Value> {
        let sid = id_seg(service_id)?;
        self.send(
            self.http.get(self.url(&format!("/api/services/{sid}"))),
            true,
        )
        .await
    }

    pub async fn service_command(&self, service_id: &str, kind: &str) -> Result<Value> {
        let sid = id_seg(service_id)?;
        let body = CommandRequest { kind };
        self.send(
            self.http
                .post(self.url(&format!("/api/services/{sid}/commands")))
                .json(&body),
            false,
        )
        .await
    }

    pub async fn stop_service(&self, service_id: &str) -> Result<Value> {
        let sid = id_seg(service_id)?;
        self.send(
            self.http
                .post(self.url(&format!("/api/services/{sid}/stop"))),
            false,
        )
        .await
    }

    pub async fn delete_agent(&self, agent_id: &str) -> Result<Value> {
        let aid = id_seg(agent_id)?;
        self.send(
            self.http.delete(self.url(&format!("/api/agents/{aid}"))),
            false,
        )
        .await
    }

    pub fn with_token(&self, token: &str) -> Self {
        Self {
            token: token.to_string(),
            ..self.clone()
        }
    }

    pub async fn service_health(&self, service_id: &str) -> Result<Value> {
        let sid = id_seg(service_id)?;
        self.send(
            self.http
                .get(self.url(&format!("/api/services/{sid}/health"))),
            true,
        )
        .await
    }

    pub async fn governance_catalog(&self, f: &CatalogFilter) -> Result<Value> {
        let query: Vec<(&str, &str)> = [
            ("exchange", &f.exchange),
            ("market_type", &f.market_type),
            ("symbol", &f.symbol),
            ("datatype", &f.datatype),
            ("presence", &f.presence),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.as_deref().map(|v| (key, v)))
        .collect();
        self.send(
            self.http
                .get(self.url("/api/collectors/live"))
                .query(&query),
            true,
        )
        .await
    }

    pub async fn instruments(&self, f: &InstrumentFilter) -> Result<Value> {
        let limit = f.limit.map(|limit| limit.to_string());
        let query: Vec<(&str, &str)> = [
            ("venue", &f.venue),
            ("market_type", &f.market_type),
            ("q", &f.q),
            ("limit", &limit),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.as_deref().map(|v| (key, v)))
        .collect();
        self.send(
            self.http.get(self.url("/api/instruments")).query(&query),
            true,
        )
        .await
    }

    pub async fn stream_scorecard(
        &self,
        exchange: &str,
        market_type: &str,
        symbol: &str,
        datatype: &str,
        window_secs: Option<u64>,
    ) -> Result<Value> {
        let path = scorecard_path(exchange, market_type, symbol, datatype);
        let query: Vec<(&str, String)> = window_secs
            .map(|w| vec![("window_secs", w.to_string())])
            .unwrap_or_default();
        self.send(self.http.get(self.url(&path)).query(&query), true)
            .await
    }

    pub async fn governance_datasets(&self) -> Result<Value> {
        self.send(self.http.get(self.url("/api/governance/datasets")), true)
            .await
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    async fn send<R: DeserializeOwned>(
        &self,
        req: reqwest::RequestBuilder,
        idempotent: bool,
    ) -> Result<R> {
        let req = req.bearer_auth(&self.token);
        let resp = if idempotent {
            self.retry.idempotent(req).await
        } else {
            self.retry.mutating(req).await
        }
        .context("overseer request")?;
        if !resp.status().is_success() {
            return Err(BackendError::from_response("overseer", resp).await.into());
        }
        let text = resp.text().await.unwrap_or_default();
        serde_json::from_str(&text).context("parse overseer response")
    }
}

pub fn scorecard_path(exchange: &str, market_type: &str, symbol: &str, datatype: &str) -> String {
    format!(
        "/api/streams/{}/{}/{}/{}/scorecard",
        seg(exchange),
        seg(market_type),
        seg(symbol),
        seg(datatype),
    )
}

pub const MANIFEST_FLUSH_THRESHOLD: u32 = 300;

pub fn build_market_manifest(spec: &DataAgentSpec) -> String {
    let dt = &spec.datatypes;
    let depth = dt.orderbook_depth.unwrap_or(50);
    let output_dir = spec
        .output_dir
        .clone()
        .unwrap_or_else(|| format!("datasets/collected/{}/", spec.exchange));

    let mut m = String::with_capacity(640);

    m.push_str("[collect]\n");
    m.push_str(&format!("exchange = \"{}\"\n", toml_basic(&spec.exchange)));
    m.push_str(&format!(
        "market_type = \"{}\"\n\n",
        toml_basic(&spec.market_type)
    ));

    m.push_str("[collect.datatypes.orderbook]\n");
    m.push_str(&format!("enabled = {}\n", dt.orderbook));
    m.push_str(&format!("depth = {depth}\n\n"));

    m.push_str("[collect.datatypes.trades]\n");
    m.push_str(&format!("enabled = {}\n\n", dt.trades));

    m.push_str("[collect.datatypes.liquidations]\n");
    m.push_str(&format!("enabled = {}\n\n", dt.liquidations));

    m.push_str("[collect.datatypes.funding_rates]\n");
    m.push_str(&format!("enabled = {}\n\n", dt.funding_rates));

    m.push_str("[collect.datatypes.open_interest]\n");
    m.push_str(&format!("enabled = {}\n\n", dt.open_interest));

    if let Some(sync) = &spec.sync {
        m.push_str("[collect.sync]\n");
        m.push_str(&format!(
            "sync_mode = \"{}\"\n",
            toml_basic(&wire_name(&sync.sync_mode))
        ));
        m.push_str(&format!("flush_threshold = {}\n\n", sync.flush_threshold));
        m.push_str("[collect.sync.update_frequency]\n");
        m.push_str(&format!("value = {}\n", sync.update_frequency.value));
        m.push_str(&format!(
            "unit = \"{}\"\n\n",
            toml_basic(&wire_name(&sync.update_frequency.unit))
        ));
    }

    m.push_str("[[collect.output]]\n");
    m.push_str("type = \"parquet\"\n");
    m.push_str(&format!("dir = \"{}\"\n\n", toml_basic(&output_dir)));
    m.push_str("[[collect.output]]\n");
    m.push_str("type = \"terminal\"\n\n");

    for symbol in &spec.symbols {
        m.push_str("[[workers]]\n");
        m.push_str(&format!("symbol = \"{}\"\n\n", toml_basic(symbol)));
    }

    m
}

fn wire_name<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(name)) => name,
        _ => String::new(),
    }
}

fn toml_basic(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{0C}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\u{:04X}", c as u32))
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deploy_answer_keeps_its_warnings_and_omits_none() {
        let mut body = serde_json::json!({
            "service_id": "s", "binding_id": "b", "gateway_url": "g", "token": "t"
        });
        let quiet: DeployResponse = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(serde_json::to_value(&quiet).unwrap(), body);
        body["warnings"] = serde_json::json!(["not trading"]);
        let warned: DeployResponse = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(serde_json::to_value(&warned).unwrap(), body);
    }
    use crate::types::{Datatypes, SyncSpec};
    use aetelier_types::config::markets::market_config::{GridFrequency, SyncMode, TimeUnit};

    fn spec() -> DataAgentSpec {
        DataAgentSpec {
            exchange: "binance".into(),
            symbols: vec!["BTCUSDT".into()],
            market_type: "spot".into(),
            datatypes: Datatypes::default(),
            output_dir: None,
            managed: true,
            region: None,
            sync: Some(SyncSpec::default()),
        }
    }

    #[test]
    fn manifest_has_required_sections() {
        let m = build_market_manifest(&spec());
        assert!(m.contains("[collect]"));
        assert!(m.contains("exchange = \"binance\""));
        assert!(m.contains("market_type = \"spot\""));
        assert!(m.contains("[[workers]]"));
        assert!(m.contains("symbol = \"BTCUSDT\""));
    }

    #[test]
    fn manifest_flushes_every_300_ticks() {
        let m = build_market_manifest(&spec());
        assert!(m.contains("\nflush_threshold = 300\n"), "{m}");
        assert!(!m.contains("36000"), "{m}");
    }

    #[test]
    fn deploy_request_forwards_managed() {
        for managed in [true, false] {
            let mut s = spec();
            s.managed = managed;
            let manifest = build_market_manifest(&s);
            let body = serde_json::to_value(deploy_request(&s, "market", &manifest)).unwrap();
            assert_eq!(body["managed"], managed);
            assert_eq!(body["kind"], "market");
            assert_eq!(body["manifest_toml"], manifest);
        }
    }

    #[test]
    fn manifest_writes_each_sync_mode_by_its_wire_name() {
        for (mode, wire) in [
            (SyncMode::OnOrderbook, "on_orderbook"),
            (SyncMode::OnTrade, "on_trade"),
            (SyncMode::OnLiquidation, "on_liquidation"),
            (SyncMode::OnTime, "on_time"),
        ] {
            let mut s = spec();
            s.sync = Some(SyncSpec {
                sync_mode: mode,
                ..SyncSpec::default()
            });
            let m = build_market_manifest(&s);
            assert!(m.contains(&format!("\nsync_mode = \"{wire}\"\n")), "{m}");
        }
    }

    #[test]
    fn manifest_writes_a_custom_grid_and_flush() {
        let mut s = spec();
        s.sync = Some(SyncSpec {
            sync_mode: SyncMode::OnTime,
            update_frequency: GridFrequency {
                value: 5,
                unit: TimeUnit::Secs,
            },
            flush_threshold: 1200,
        });
        let m = build_market_manifest(&s);
        assert!(
            m.contains("[collect.sync]\nsync_mode = \"on_time\"\nflush_threshold = 1200\n"),
            "{m}"
        );
        assert!(
            m.contains("[collect.sync.update_frequency]\nvalue = 5\nunit = \"Secs\"\n"),
            "{m}"
        );
    }

    #[test]
    fn manifest_default_grid_is_on_trade_every_100_millis() {
        let m = build_market_manifest(&spec());
        assert!(
            m.contains("sync_mode = \"on_trade\"\nflush_threshold = 300\n"),
            "{m}"
        );
        assert!(m.contains("value = 100\nunit = \"Millis\"\n"), "{m}");
    }

    #[test]
    fn a_data_manifest_has_no_sync_section() {
        let mut s = spec();
        s.sync = None;
        let m = build_market_manifest(&s);
        assert!(!m.contains("[collect.sync"), "{m}");
        assert!(m.contains("[[workers]]"), "{m}");
    }

    #[test]
    fn manifest_carries_every_datatype_flag() {
        let mut s = spec();
        s.datatypes = Datatypes {
            orderbook: false,
            orderbook_depth: Some(25),
            trades: false,
            liquidations: true,
            funding_rates: true,
            open_interest: true,
        };
        let m = build_market_manifest(&s);
        for (table, enabled) in [
            ("orderbook", false),
            ("trades", false),
            ("liquidations", true),
            ("funding_rates", true),
            ("open_interest", true),
        ] {
            assert!(
                m.contains(&format!(
                    "[collect.datatypes.{table}]\nenabled = {enabled}\n"
                )),
                "{table}: {m}"
            );
        }
    }

    #[test]
    fn manifest_omits_metadata_block() {
        assert!(!build_market_manifest(&spec()).contains("[metadata]"));
    }

    #[test]
    fn manifest_escapes_injection_in_user_fields() {
        let mut s = spec();
        s.exchange = "binance\"\n[evil]\nkey = \"x".into();
        s.symbols = vec!["BTC\"\ninjected = \"1".into()];
        let m = build_market_manifest(&s);
        assert!(!m.contains("\n[evil]\n"), "table header injected:\n{m}");
        assert!(!m.contains("\ninjected = "), "key injected:\n{m}");
        assert!(m.contains("\\n[evil]"), "newline not escaped:\n{m}");
    }
}
