use anyhow::{Context, Result};
use serde_json::Value;

use crate::error::BackendError;
use crate::retry::Retry;

#[derive(Clone)]
pub struct OverwatchClient {
    base: String,
    http: reqwest::Client,
    retry: Retry,
}

impl OverwatchClient {
    pub fn new(base: &str) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base: base.trim_end_matches('/').to_string(),
            http,
            retry: Retry::from_env(),
        }
    }

    pub async fn collector_options(&self) -> Result<Value> {
        let req = self
            .http
            .get(format!("{}/api/collectors/catalog", self.base));
        let resp = self
            .retry
            .idempotent(req)
            .await
            .context("overwatch request")?;
        if !resp.status().is_success() {
            return Err(BackendError::from_response("overwatch", resp).await.into());
        }
        let text = resp.text().await.unwrap_or_default();
        serde_json::from_str(&text).context("parse overwatch response")
    }
}
