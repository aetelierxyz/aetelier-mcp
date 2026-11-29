use anyhow::Result;
use serde_json::{json, Map, Value};

use crate::overplex::OverplexClient;

const FIELDS: [(&str, Option<u32>); 8] = [
    ("exchange", None),
    ("region", None),
    ("region_city", None),
    ("score", Some(3)),
    ("ws_median_ms", Some(1)),
    ("rest_median_ms", Some(1)),
    ("confidence", None),
    ("probed_at", None),
];

fn round_to(v: f64, decimals: u32) -> f64 {
    let f = 10f64.powi(decimals as i32);
    (v * f).round() / f
}

fn project(row: &Value) -> Value {
    let mut out = Map::new();
    for (key, decimals) in FIELDS {
        let Some(v) = row.get(key) else { continue };
        let v = match (decimals, v.as_f64()) {
            (Some(d), Some(n)) => json!(round_to(n, d)),
            _ => v.clone(),
        };
        out.insert(key.to_string(), v);
    }
    Value::Object(out)
}

pub async fn query_colocation(client: &OverplexClient, exchange: Option<&str>) -> Result<Value> {
    let path = match exchange {
        Some(e) => format!("/api/colocation/venues/{}", urlencode(e)),
        None => "/api/colocation/venues".to_string(),
    };
    let body = client.get(&path).await?;
    let rows: Vec<Value> = body["venues"]
        .as_array()
        .map(|a| a.iter().map(project).collect())
        .unwrap_or_default();
    Ok(json!({ "count": rows.len(), "exchanges": rows }))
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_to_the_published_field_set() {
        let row = json!({
            "exchange": "binance", "region": "ap-northeast-1", "region_city": "Tokyo",
            "lat": 35.6, "lon": 139.7, "radius_m": 50000, "method": "ip",
            "confidence": 0.93, "rest_median_ms": 12.55555, "ws_median_ms": 8.2444,
            "success_rate": 0.999, "stability": 0.97, "score": 9.4239,
            "region_evidence": 42, "region_ip_total": 100, "rationale": "anycast",
            "probed_at": 1700000000i64
        });
        let p = project(&row);
        let o = p.as_object().unwrap();
        assert_eq!(o.len(), 8, "tool contract is 8 fields");
        for absent in ["lat", "lon", "radius_m", "method", "rationale", "stability"] {
            assert!(
                !o.contains_key(absent),
                "{absent} must not reach the tool result"
            );
        }
        assert_eq!(o["score"], json!(9.424));
        assert_eq!(o["ws_median_ms"], json!(8.2));
        assert_eq!(o["rest_median_ms"], json!(12.6));
        assert_eq!(o["exchange"], json!("binance"));
        assert_eq!(o["probed_at"], json!(1700000000i64));
    }

    #[test]
    fn missing_field_is_omitted_not_null() {
        let p = project(&json!({ "exchange": "okx" }));
        let o = p.as_object().unwrap();
        assert_eq!(o.len(), 1);
        assert!(!o.contains_key("score"));
    }

    #[test]
    fn path_segment_is_encoded() {
        assert_eq!(urlencode("binance"), "binance");
        assert_eq!(urlencode("a/b"), "a%2Fb");
        assert_eq!(urlencode("x' OR 1=1--"), "x%27%20OR%201%3D1--");
    }
}
