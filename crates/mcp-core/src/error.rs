use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::retry::retry_after;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Topup {
    pub sku: String,
    pub units: u64,
    pub price_usdc: String,
    pub catalog_url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackendError {
    #[serde(skip)]
    pub service: &'static str,
    #[serde(rename = "http_status")]
    pub status: u16,
    #[serde(skip)]
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub need: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub have: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topup: Option<Option<Topup>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub docs_url: Option<String>,
}

impl BackendError {
    pub fn from_body(service: &'static str, status: u16, body: &str) -> Self {
        let trimmed = body.trim();
        let parsed: Option<Value> = serde_json::from_str(trimmed).ok();
        let field = |key: &str| parsed.as_ref().and_then(|v| v.get(key));
        let text = |key: &str| field(key).and_then(Value::as_str).map(String::from);
        let count = |key: &str| field(key).and_then(Value::as_u64);
        Self {
            service,
            status,
            message: text("error").unwrap_or_else(|| trimmed.to_string()),
            retry_after: None,
            code: text("code"),
            category: text("category"),
            kind: text("kind"),
            need: count("need"),
            have: field("have").and_then(Value::as_i64),
            topup: field("topup").and_then(|topup| match topup {
                Value::Null => Some(None),
                topup => Topup::deserialize(topup).ok().map(Some),
            }),
            docs_url: text("docs_url"),
        }
    }

    pub async fn from_response(service: &'static str, response: reqwest::Response) -> Self {
        let status = response.status().as_u16();
        let retry_after = retry_after(response.headers());
        let body = response.text().await.unwrap_or_default();
        Self {
            retry_after,
            ..Self::from_body(service, status, &body)
        }
    }

    pub fn refusal(&self, error: String) -> Value {
        let mut reply = match serde_json::to_value(self) {
            Ok(Value::Object(fields)) => fields,
            _ => Map::new(),
        };
        reply.insert("ok".into(), Value::Bool(false));
        reply.insert("error".into(), Value::String(error));
        Value::Object(reply)
    }
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}: {}", self.service, self.status, self.message)
    }
}

impl std::error::Error for BackendError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissingApiKey;

impl fmt::Display for MissingApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("missing API key")
    }
}

impl std::error::Error for MissingApiKey {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SHORT: &str = r#"{"code":"INSUFFICIENT_COMPUTE_TOKENS","error":"this fit costs 2 compute tokens; your balance is 0","category":"units","kind":"compute","need":2,"have":0,"topup":{"sku":"compute_100","units":100,"price_usdc":"1.0","catalog_url":"https://aetelier.xyz/api/payments/catalog"},"docs_url":"https://aetelier.xyz/docs/help/errors/#insufficient-compute-tokens"}"#;

    #[test]
    fn envelope_body_extracts_fields() {
        let e = BackendError::from_body(
            "overseer",
            402,
            r#"{"error":"payment required: insufficient DATA token balance (0)","code":"INSUFFICIENT_DATA_TOKENS","docs_url":"https://aetelier.xyz/docs/help/errors/#insufficient_data_tokens"}"#,
        );
        assert_eq!(e.code.as_deref(), Some("INSUFFICIENT_DATA_TOKENS"));
        assert_eq!(
            e.docs_url.as_deref(),
            Some("https://aetelier.xyz/docs/help/errors/#insufficient_data_tokens")
        );
        assert_eq!(
            e.to_string(),
            "overseer 402: payment required: insufficient DATA token balance (0)"
        );
    }

    #[test]
    fn plain_body_passes_through() {
        let e = BackendError::from_body("overseer", 503, "upstream draining");
        assert_eq!(e.code, None);
        assert_eq!(e.docs_url, None);
        assert_eq!(e.to_string(), "overseer 503: upstream draining");
        assert_eq!(
            e.refusal(e.to_string()),
            json!({ "ok": false, "error": "overseer 503: upstream draining", "http_status": 503 })
        );
    }

    #[test]
    fn a_units_refusal_keeps_the_shortfall_and_the_bundle_that_clears_it() {
        let e = BackendError::from_body("overdex", 402, SHORT);
        assert_eq!(e.category.as_deref(), Some("units"));
        assert_eq!(e.kind.as_deref(), Some("compute"));
        assert_eq!((e.need, e.have), (Some(2), Some(0)));
        assert_eq!(
            e.topup,
            Some(Some(Topup {
                sku: "compute_100".into(),
                units: 100,
                price_usdc: "1.0".into(),
                catalog_url: "https://aetelier.xyz/api/payments/catalog".into(),
            }))
        );
        assert_eq!(
            e.to_string(),
            "overdex 402: this fit costs 2 compute tokens; your balance is 0"
        );
        let mut expected: Value = serde_json::from_str(SHORT).unwrap();
        expected["ok"] = json!(false);
        expected["error"] =
            json!("overdex 402: this fit costs 2 compute tokens; your balance is 0");
        expected["http_status"] = json!(402);
        assert_eq!(e.refusal(e.to_string()), expected);
    }

    #[test]
    fn a_null_topup_stays_null_a_debt_is_kept_and_malformed_fields_are_dropped() {
        let none = BackendError::from_body(
            "overseer",
            402,
            r#"{"code":"INSUFFICIENT_DATA_TOKENS","error":"e","category":"units","kind":"data","need":30000,"have":0,"topup":null}"#,
        );
        assert_eq!(none.topup, Some(None));
        let reply = none.refusal("e".into());
        assert_eq!(reply["topup"], Value::Null);
        assert!(reply.as_object().unwrap().contains_key("topup"));
        assert_eq!(reply["need"], json!(30000));
        let owing = BackendError::from_body(
            "overseer",
            402,
            r#"{"code":"INSUFFICIENT_DATA_TOKENS","error":"e","category":"units","kind":"data","need":2,"have":-150,"topup":{"sku":"data_1000","units":1000,"price_usdc":"10.0","catalog_url":"https://aetelier.xyz/api/payments/catalog"}}"#,
        );
        assert_eq!((owing.need, owing.have), (Some(2), Some(-150)));
        assert_eq!(owing.refusal("e".into())["have"], json!(-150));
        let odd = BackendError::from_body(
            "overseer",
            402,
            r#"{"code":"X","error":"e","need":-1,"have":1.5,"topup":{"sku":"data_100"},"category":7}"#,
        );
        assert_eq!(
            (odd.need, odd.have, odd.category.as_deref()),
            (None, None, None)
        );
        assert_eq!(odd.topup, None);
        assert_eq!(
            odd.refusal("e".into()),
            json!({ "ok": false, "error": "e", "http_status": 402, "code": "X" })
        );
    }

    #[test]
    fn an_access_refusal_has_no_shortfall_and_passes_its_category() {
        let e = BackendError::from_body(
            "overseer",
            402,
            r#"{"code":"TIER_TOO_LOW","error":"payment required: managed agents are not included in the free tier","category":"access","docs_url":"https://aetelier.xyz/docs/help/errors/#tier-too-low"}"#,
        );
        assert_eq!(
            e.refusal(e.to_string()),
            json!({
                "ok": false,
                "error": "overseer 402: payment required: managed agents are not included in the free tier",
                "http_status": 402,
                "code": "TIER_TOO_LOW",
                "category": "access",
                "docs_url": "https://aetelier.xyz/docs/help/errors/#tier-too-low"
            })
        );
    }

    #[test]
    fn the_retry_after_wait_is_part_of_the_refusal() {
        let e = BackendError {
            retry_after: Some(5),
            ..BackendError::from_body(
                "payments",
                503,
                r#"{"code":"KEY_CHECK_UNAVAILABLE","error":"api key check unavailable, retry shortly"}"#,
            )
        };
        assert_eq!(
            e.refusal("payments answered HTTP 503".into()),
            json!({
                "ok": false,
                "error": "payments answered HTTP 503",
                "http_status": 503,
                "retry_after": 5,
                "code": "KEY_CHECK_UNAVAILABLE"
            })
        );
    }
}
