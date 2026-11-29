use anyhow::{Context, Result};
use serde_json::Value;

use crate::retry::Retry;
use crate::types::{FitParams, ForecastParams};
use crate::url::id_seg;

#[derive(Clone)]
pub struct OverdexClient {
    base: String,
    token: String,
    http: reqwest::Client,
    retry: Retry,
}

impl OverdexClient {
    pub fn new(base: &str, token: &str) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(330))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
            http,
            retry: Retry::from_env(),
        }
    }

    pub fn with_token(&self, token: &str) -> Self {
        Self {
            token: token.to_string(),
            ..self.clone()
        }
    }

    pub async fn datasets(&self) -> Result<Value> {
        self.get("/api/collectors/datasets").await
    }

    pub async fn pricing(&self) -> Result<Value> {
        self.get("/api/pricing").await
    }

    pub async fn create_fit(&self, params: &FitParams) -> Result<Value> {
        self.post_json("/api/fits", params).await
    }

    pub async fn list_fits(&self) -> Result<Value> {
        self.get("/api/fits").await
    }

    pub async fn get_fit(&self, fit_id: &str) -> Result<Value> {
        let fid = id_seg(fit_id)?;
        self.get(&format!("/api/fits/{fid}")).await
    }

    pub async fn forecast(&self, fit_id: &str, params: &ForecastParams) -> Result<Value> {
        let fid = id_seg(fit_id)?;
        self.post_json(&format!("/api/fits/{fid}/forecast"), params)
            .await
    }

    async fn get(&self, path: &str) -> Result<Value> {
        let req = self
            .http
            .get(format!("{}{}", self.base, path))
            .bearer_auth(&self.token);
        let resp = self
            .retry
            .idempotent(req)
            .await
            .context("overdex request")?;
        Self::parse(resp).await
    }

    async fn post_json<T: serde::Serialize>(&self, path: &str, body: &T) -> Result<Value> {
        let req = self
            .http
            .post(format!("{}{}", self.base, path))
            .bearer_auth(&self.token)
            .json(body);
        let resp = self.retry.mutating(req).await.context("overdex request")?;
        Self::parse(resp).await
    }

    async fn parse(resp: reqwest::Response) -> Result<Value> {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(
                crate::error::BackendError::from_body("overdex", status.as_u16(), &text).into(),
            );
        }
        serde_json::from_str(&text).context("parse overdex response")
    }
}
