use anyhow::{Context, Result};
use serde_json::Value;

use crate::error::BackendError;

#[derive(Clone)]
pub struct OverplexClient {
    base: String,
    token: String,
    http: reqwest::Client,
}

impl OverplexClient {
    pub fn new(base: &str, token: &str) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
            http,
        }
    }

    pub fn with_token(&self, token: &str) -> Self {
        Self {
            token: token.to_string(),
            ..self.clone()
        }
    }

    pub async fn get(&self, path: &str) -> Result<Value> {
        let url = format!("{}{}", self.base, path);
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&self.token)
            .send()
            .await
            .context("overplex request")?;
        if !resp.status().is_success() {
            return Err(BackendError::from_response("overplex", resp).await.into());
        }
        let text = resp.text().await.unwrap_or_default();
        serde_json::from_str(&text).context("overplex response was not JSON")
    }
}
