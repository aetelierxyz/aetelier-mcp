use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::error::BackendError;
use crate::retry::Retry;
use crate::url::id_seg;

pub const SWARMS_PATH: &str = "/api/swarms";
pub const ROUND_RATE: &str = "swarm_round_compute";
pub const ROUNDS_LIMIT_MAX: u32 = 1000;
pub const BILLING: &str = "create_swarm refuses with INSUFFICIENT_COMPUTE_TOKENS while the compute balance is below cost_compute. Nothing is debited at creation: cost_compute is debited once, when the run converges.";

#[derive(Clone)]
pub struct OvermindClient {
    base: String,
    token: String,
    http: reqwest::Client,
    retry: Retry,
}

impl OvermindClient {
    pub fn new(base: &str, token: &str) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(60))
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

    pub async fn create_swarm(&self, spec: &Value) -> Result<Value> {
        if !spec.is_object() {
            bail!("invalid spec: must be a JSON object");
        }
        let req = self
            .http
            .post(format!("{}{SWARMS_PATH}", self.base))
            .query(&[("launch", "sandbox")])
            .bearer_auth(&self.token)
            .json(spec);
        let resp = self.retry.mutating(req).await.context("overmind request")?;
        Self::parse(resp).await
    }

    pub async fn list_swarms(&self) -> Result<Value> {
        self.get(SWARMS_PATH, &[]).await
    }

    pub async fn get_swarm(&self, swarm_id: &str) -> Result<Value> {
        self.get(&swarm_path(swarm_id)?, &[]).await
    }

    pub async fn rounds(&self, swarm_id: &str, limit: Option<u32>) -> Result<Value> {
        let path = format!("{}/rounds", swarm_path(swarm_id)?);
        let query = rounds_query(limit)?;
        self.get(&path, &query).await
    }

    pub async fn abort_swarm(&self, swarm_id: &str) -> Result<Value> {
        let req = self
            .http
            .post(format!("{}{}/abort", self.base, swarm_path(swarm_id)?))
            .bearer_auth(&self.token);
        let resp = self.retry.mutating(req).await.context("overmind request")?;
        Self::parse(resp).await
    }

    async fn get(&self, path: &str, query: &[(&'static str, String)]) -> Result<Value> {
        let req = self
            .http
            .get(format!("{}{}", self.base, path))
            .query(query)
            .bearer_auth(&self.token);
        let resp = self
            .retry
            .idempotent(req)
            .await
            .context("overmind request")?;
        Self::parse(resp).await
    }

    async fn parse(resp: reqwest::Response) -> Result<Value> {
        if !resp.status().is_success() {
            return Err(BackendError::from_response("overmind", resp).await.into());
        }
        let text = resp.text().await.unwrap_or_default();
        serde_json::from_str(&text).context("parse overmind response")
    }
}

pub fn swarm_path(swarm_id: &str) -> Result<String> {
    Ok(format!("{SWARMS_PATH}/{}", id_seg(swarm_id)?))
}

pub fn rounds_query(limit: Option<u32>) -> Result<Vec<(&'static str, String)>> {
    match limit {
        Some(limit) if !(1..=ROUNDS_LIMIT_MAX).contains(&limit) => {
            bail!("invalid limit {limit}: 1 to {ROUNDS_LIMIT_MAX}")
        }
        Some(limit) => Ok(vec![("limit", limit.to_string())]),
        None => Ok(Vec::new()),
    }
}

pub fn swarm_cost(rate: i64, members: u64, rounds_max: u64) -> i64 {
    let members = i64::try_from(members).unwrap_or(i64::MAX);
    let rounds = i64::try_from(rounds_max).unwrap_or(i64::MAX);
    rate.saturating_mul(members).saturating_mul(rounds)
}

pub fn round_rate(catalog: &Value) -> Option<i64> {
    catalog.get("action_rates")?.get(ROUND_RATE)?.as_i64()
}

pub fn compute_balance(entitlements: &Value) -> Option<i64> {
    entitlements.get("tokens")?.get("compute")?.as_i64()
}

pub fn quote(rate: i64, members: u64, rounds_max: u64, balance: Option<i64>) -> Value {
    let cost = swarm_cost(rate, members, rounds_max);
    json!({
        "ok": true,
        "rate_compute_per_member_round": rate,
        "members": members,
        "rounds_max": rounds_max,
        "cost_compute": cost,
        "balance_compute": balance,
        "affordable": balance.map(|have| have >= cost),
        "short_by": balance.map(|have| cost.saturating_sub(have).max(0)),
        "billing": BILLING,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_is_rate_times_members_times_rounds_and_saturates() {
        assert_eq!(swarm_cost(1, 4, 500), 2_000);
        assert_eq!(swarm_cost(3, 16, 2_000), 96_000);
        assert_eq!(swarm_cost(0, 16, 2_000), 0);
        assert_eq!(swarm_cost(2, u64::MAX, 2), i64::MAX);
        assert_eq!(swarm_cost(i64::MAX, 2, 2), i64::MAX);
    }

    #[test]
    fn the_rate_and_the_balance_are_read_from_the_served_documents() {
        let catalog =
            json!({ "action_rates": { "swarm_round_compute": 1, "hawkes_fit_compute": 2 } });
        assert_eq!(round_rate(&catalog), Some(1));
        assert_eq!(round_rate(&json!({ "action_rates": {} })), None);
        assert_eq!(round_rate(&json!({})), None);
        let entitlements = json!({ "tokens": { "data": 7, "compute": 50 } });
        assert_eq!(compute_balance(&entitlements), Some(50));
        assert_eq!(compute_balance(&json!({ "tokens": {} })), None);
    }

    #[test]
    fn a_quote_says_whether_the_balance_covers_the_run() {
        assert_eq!(
            quote(1, 4, 500, Some(50)),
            json!({
                "ok": true,
                "rate_compute_per_member_round": 1,
                "members": 4,
                "rounds_max": 500,
                "cost_compute": 2_000,
                "balance_compute": 50,
                "affordable": false,
                "short_by": 1_950,
                "billing": BILLING,
            })
        );
        let covered = quote(1, 4, 500, Some(2_000));
        assert_eq!(covered["affordable"], true);
        assert_eq!(covered["short_by"], 0);
        let in_debt = quote(1, 2, 10, Some(-5));
        assert_eq!(in_debt["affordable"], false);
        assert_eq!(in_debt["short_by"], 25);
    }

    #[test]
    fn a_quote_without_a_balance_leaves_the_verdict_null() {
        let q = quote(1, 4, 500, None);
        assert_eq!(q["cost_compute"], 2_000);
        assert_eq!(q["balance_compute"], Value::Null);
        assert_eq!(q["affordable"], Value::Null);
        assert_eq!(q["short_by"], Value::Null);
    }

    #[test]
    fn swarm_paths_take_one_safe_segment() {
        assert_eq!(
            swarm_path("3f2b8c1e-0000-4000-8000-000000000001").unwrap(),
            "/api/swarms/3f2b8c1e-0000-4000-8000-000000000001"
        );
        for bad in ["", "a/b", "..", "a?b", "a b"] {
            assert!(swarm_path(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_rounds_limit_is_checked_before_any_request() {
        assert_eq!(rounds_query(None).unwrap(), Vec::new());
        assert_eq!(
            rounds_query(Some(25)).unwrap(),
            vec![("limit", "25".to_string())]
        );
        for bad in [0, ROUNDS_LIMIT_MAX + 1] {
            assert!(rounds_query(Some(bad)).is_err(), "{bad}");
        }
    }
}
