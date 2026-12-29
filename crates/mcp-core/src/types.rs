use aetelier_types::config::markets::market_config::{GridFrequency, SyncMode, TimeUnit};
use serde::{Deserialize, Serialize};

use crate::overseer::MANIFEST_FLUSH_THRESHOLD;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Datatypes {
    pub orderbook: bool,
    pub orderbook_depth: Option<u32>,
    pub trades: bool,
    pub liquidations: bool,
    pub funding_rates: bool,
    pub open_interest: bool,
}

impl Default for Datatypes {
    fn default() -> Self {
        Self {
            orderbook: true,
            orderbook_depth: Some(50),
            trades: true,
            liquidations: false,
            funding_rates: false,
            open_interest: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DataAgentSpec {
    pub exchange: String,
    pub symbols: Vec<String>,
    pub market_type: String,
    pub datatypes: Datatypes,
    pub output_dir: Option<String>,
    pub managed: bool,
    pub region: Option<String>,
    pub sync: Option<SyncSpec>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncSpec {
    pub sync_mode: SyncMode,
    pub update_frequency: GridFrequency,
    pub flush_threshold: u32,
}

impl Default for SyncSpec {
    fn default() -> Self {
        Self {
            sync_mode: SyncMode::OnTrade,
            update_frequency: GridFrequency {
                value: 100,
                unit: TimeUnit::Millis,
            },
            flush_threshold: MANIFEST_FLUSH_THRESHOLD,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct FitParams {
    pub dataset_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub train_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gap_threshold_secs: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_iter: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tolerance: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub learning_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aggregate: Option<bool>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ForecastParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n_forecast: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mc_paths: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct InstrumentFilter {
    pub venue: Option<String>,
    pub market_type: Option<String>,
    pub q: Option<String>,
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, Default)]
pub struct CatalogFilter {
    pub exchange: Option<String>,
    pub market_type: Option<String>,
    pub symbol: Option<String>,
    pub datatype: Option<String>,
    pub presence: Option<String>,
}
