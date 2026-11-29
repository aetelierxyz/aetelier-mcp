use anyhow::{bail, Context, Result};
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::Url;
use serde_json::{json, Value};

use crate::mcp_client::{McpClient, ToolDef};

pub const URL_VAR: &str = "AETELIER_MCP_LLM_URL";
pub const MODEL_VAR: &str = "AETELIER_MCP_LLM_MODEL";
pub const AUTH_HEADER_VAR: &str = "AETELIER_MCP_LLM_AUTH_HEADER";
pub const API_KEY_VAR_VAR: &str = "AETELIER_MCP_LLM_API_KEY_VAR";
pub const VERSION_HEADER_VAR: &str = "AETELIER_MCP_LLM_VERSION_HEADER";
pub const VERSION_VAR: &str = "AETELIER_MCP_LLM_VERSION";

pub struct Llm {
    url: Url,
    model: String,
    auth_header: HeaderName,
    api_key: HeaderValue,
    version_header: Option<(HeaderName, HeaderValue)>,
    http: reqwest::Client,
    max_tokens: u32,
    price_in_per_mtok: f64,
    price_out_per_mtok: f64,
    usd_budget: f64,
}

impl Llm {
    pub fn from_env() -> Result<Option<Self>> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Option<Self>> {
        let get = |key: &str| {
            lookup(key)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let Some(url) = get(URL_VAR) else {
            return Ok(None);
        };
        let url = Url::parse(&url).with_context(|| format!("{URL_VAR} is not a valid URL"))?;
        if !(url.scheme() == "https" || (url.scheme() == "http" && is_loopback(&url))) {
            bail!("{URL_VAR} must be an https URL, or http on a loopback host");
        }
        let required = |key: &str| {
            get(key).with_context(|| format!("{URL_VAR} is set, so {key} must be set too"))
        };
        let model = required(MODEL_VAR)?;
        let auth_header = header_name(AUTH_HEADER_VAR, &required(AUTH_HEADER_VAR)?)?;
        let key_var = required(API_KEY_VAR_VAR)?;
        let api_key = get(&key_var)
            .with_context(|| format!("{API_KEY_VAR_VAR} names {key_var}, which is not set"))?;
        let mut api_key = HeaderValue::from_str(&api_key)
            .with_context(|| format!("{key_var} does not fit in a header value"))?;
        api_key.set_sensitive(true);
        let version_header = match (get(VERSION_HEADER_VAR), get(VERSION_VAR)) {
            (Some(name), Some(value)) => Some((
                header_name(VERSION_HEADER_VAR, &name)?,
                HeaderValue::from_str(&value)
                    .with_context(|| format!("{VERSION_VAR} does not fit in a header value"))?,
            )),
            (None, None) => None,
            _ => bail!("set {VERSION_HEADER_VAR} and {VERSION_VAR} together"),
        };
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("build the LLM HTTP client")?;
        Ok(Some(Self {
            url,
            model,
            auth_header,
            api_key,
            version_header,
            http,
            max_tokens: env_num(&lookup, "AETELIER_MCP_MAX_TOKENS", 1024.0) as u32,
            price_in_per_mtok: env_num(&lookup, "AETELIER_MCP_PRICE_IN", 1.0),
            price_out_per_mtok: env_num(&lookup, "AETELIER_MCP_PRICE_OUT", 5.0),
            usd_budget: env_num(&lookup, "AETELIER_MCP_USD_BUDGET", 1.00),
        }))
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn budget(&self) -> f64 {
        self.usd_budget
    }

    fn body(&self, system: &str, tools: &[Value], messages: &[Value]) -> Value {
        json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "system": system,
            "tools": tools,
            "messages": messages,
        })
    }

    fn request(&self, body: &Value) -> reqwest::RequestBuilder {
        let mut request = self
            .http
            .post(self.url.clone())
            .header(self.auth_header.clone(), self.api_key.clone());
        if let Some((name, value)) = &self.version_header {
            request = request.header(name.clone(), value.clone());
        }
        request.json(body)
    }

    pub async fn run(
        &self,
        system: &str,
        task: &str,
        tools: &[ToolDef],
        mcp: &mut McpClient,
        max_turns: usize,
    ) -> Result<String> {
        let tool_specs: Vec<Value> = tools.iter().map(tool_spec).collect();

        let mut messages: Vec<Value> = vec![json!({ "role": "user", "content": task })];
        let mut final_text = String::new();
        let mut in_tokens: u64 = 0;
        let mut out_tokens: u64 = 0;

        for turn in 0..max_turns {
            let spent = self.cost(in_tokens, out_tokens);
            if spent >= self.usd_budget {
                let msg = format!(
                    "[budget] stopping before turn {turn}: est. spend ${spent:.4} >= budget ${:.2}",
                    self.usd_budget
                );
                println!("{msg}");
                return Ok(format!("{final_text}\n{msg}"));
            }

            let body = self.body(system, &tool_specs, &messages);
            let resp = self.request(&body).send().await.context("LLM request")?;
            let status = resp.status();
            let text = resp.text().await.context("LLM response")?;
            if !status.is_success() {
                bail!("the LLM endpoint answered {}: {}", status.as_u16(), text);
            }
            let v: Value = serde_json::from_str(&text).context("LLM response was not JSON")?;

            let u = v.get("usage").cloned().unwrap_or(json!({}));
            in_tokens += u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0)
                + u.get("cache_read_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                + u.get("cache_creation_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
            out_tokens += u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
            println!(
                "[usage] turn {turn}: in={in_tokens} out={out_tokens} est_spend=${:.4} / ${:.2}",
                self.cost(in_tokens, out_tokens),
                self.usd_budget
            );

            let content = v
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let stop_reason = v.get("stop_reason").and_then(Value::as_str).unwrap_or("");

            for block in &content {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        println!("\n[model] {t}");
                        final_text = t.to_string();
                    }
                }
            }

            messages.push(json!({ "role": "assistant", "content": content.clone() }));

            if stop_reason != "tool_use" {
                return Ok(final_text);
            }

            let mut tool_results: Vec<Value> = Vec::new();
            for block in &content {
                if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                    continue;
                }
                let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                let id = block.get("id").and_then(Value::as_str).unwrap_or("");
                let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                println!("[tool ->] {name} {input}");
                let result = match mcp.call_tool(name, input).await {
                    Ok(text) => text,
                    Err(e) => format!("{{\"ok\":false,\"error\":\"{e}\"}}"),
                };
                let preview: String = result.chars().take(280).collect();
                println!("[tool <-] {preview}");
                tool_results.push(json!({
                    "type": "tool_result",
                    "tool_use_id": id,
                    "content": result,
                }));
            }
            messages.push(json!({ "role": "user", "content": tool_results }));
        }

        Ok(format!(
            "{final_text}\n(stopped after {max_turns} turns; est. spend ${:.4})",
            self.cost(in_tokens, out_tokens)
        ))
    }

    fn cost(&self, in_tokens: u64, out_tokens: u64) -> f64 {
        (in_tokens as f64 / 1_000_000.0) * self.price_in_per_mtok
            + (out_tokens as f64 / 1_000_000.0) * self.price_out_per_mtok
    }
}

fn tool_spec(tool: &ToolDef) -> Value {
    json!({
        "name": tool.name,
        "description": tool.description,
        "input_schema": tool.input_schema,
    })
}

fn is_loopback(url: &Url) -> bool {
    match url.host_str() {
        Some(host) if host.eq_ignore_ascii_case("localhost") => true,
        Some(host) => host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback()),
        None => false,
    }
}

fn header_name(var: &str, name: &str) -> Result<HeaderName> {
    HeaderName::from_bytes(name.as_bytes())
        .with_context(|| format!("{var} is not a valid header name"))
}

fn env_num(lookup: &impl Fn(&str) -> Option<String>, key: &str, default: f64) -> f64 {
    lookup(key)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const KEY_VAR: &str = "TEST_PROVIDER_KEY";

    fn build(changes: &[(&str, &str)]) -> Result<Option<Llm>> {
        let env: HashMap<String, String> = [
            (URL_VAR, "https://llm.test/v1/turns"),
            (MODEL_VAR, "test-model"),
            (AUTH_HEADER_VAR, "x-test-key"),
            (API_KEY_VAR_VAR, KEY_VAR),
            (KEY_VAR, "test-key-value"),
        ]
        .iter()
        .chain(changes)
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        Llm::from_lookup(move |key| env.get(key).cloned())
    }

    fn error(changes: &[(&str, &str)]) -> String {
        match build(changes) {
            Ok(_) => panic!("{changes:?} was accepted"),
            Err(error) => error.to_string(),
        }
    }

    #[test]
    fn without_an_endpoint_the_agent_keeps_the_deterministic_policy() {
        assert!(Llm::from_lookup(|_| None).unwrap().is_none());
        assert!(build(&[(URL_VAR, "  ")]).unwrap().is_none());
    }

    #[test]
    fn an_endpoint_without_the_rest_of_the_settings_names_the_missing_one() {
        for missing in [MODEL_VAR, AUTH_HEADER_VAR, API_KEY_VAR_VAR] {
            assert_eq!(
                error(&[(missing, "")]),
                format!("{URL_VAR} is set, so {missing} must be set too")
            );
        }
        assert_eq!(
            error(&[(KEY_VAR, " ")]),
            format!("{API_KEY_VAR_VAR} names {KEY_VAR}, which is not set")
        );
        assert_eq!(
            error(&[(VERSION_HEADER_VAR, "x-test-version")]),
            format!("set {VERSION_HEADER_VAR} and {VERSION_VAR} together")
        );
        assert_eq!(
            error(&[(URL_VAR, "not a url")]),
            format!("{URL_VAR} is not a valid URL")
        );
        assert_eq!(
            error(&[(AUTH_HEADER_VAR, "bad header")]),
            format!("{AUTH_HEADER_VAR} is not a valid header name")
        );
    }

    #[test]
    fn an_endpoint_must_use_https_unless_its_host_is_loopback() {
        for url in [
            "http://llm.test/v1/turns",
            "http://localhost.llm.test/v1/turns",
            "http://127.0.0.1.llm.test/v1/turns",
            "http://192.0.2.1/v1/turns",
            "ftp://localhost/v1/turns",
            "file:///v1/turns",
        ] {
            assert_eq!(
                error(&[(URL_VAR, url)]),
                format!("{URL_VAR} must be an https URL, or http on a loopback host"),
                "{url}"
            );
        }
        for url in [
            "https://llm.test/v1/turns",
            "http://localhost:8080/v1/turns",
            "http://127.0.0.1:8080/v1/turns",
            "http://[::1]:8080/v1/turns",
        ] {
            let llm = build(&[(URL_VAR, url)]).unwrap().unwrap();
            assert_eq!(llm.request(&json!({})).build().unwrap().url().as_str(), url);
        }
    }

    #[test]
    fn requests_carry_the_configured_endpoint_headers_model_and_tools() {
        let llm = build(&[(VERSION_HEADER_VAR, "x-test-version"), (VERSION_VAR, "2")])
            .unwrap()
            .unwrap();
        assert_eq!(llm.model(), "test-model");
        let tools = [tool_spec(&ToolDef {
            name: "platform_health".into(),
            description: "Reachability".into(),
            input_schema: json!({ "type": "object" }),
        })];
        let messages = [json!({ "role": "user", "content": "task" })];
        let body = llm.body("system", &tools, &messages);
        let request = llm.request(&body).build().unwrap();
        assert_eq!(request.method(), reqwest::Method::POST);
        assert_eq!(request.url().as_str(), "https://llm.test/v1/turns");
        let headers = request.headers();
        assert_eq!(headers["x-test-key"], "test-key-value");
        assert!(headers["x-test-key"].is_sensitive());
        assert_eq!(headers["x-test-version"], "2");
        assert_eq!(headers[reqwest::header::CONTENT_TYPE], "application/json");
        let sent: Value =
            serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert_eq!(
            sent,
            json!({
                "model": "test-model",
                "max_tokens": 1024,
                "system": "system",
                "tools": [{
                    "name": "platform_health",
                    "description": "Reachability",
                    "input_schema": { "type": "object" }
                }],
                "messages": [{ "role": "user", "content": "task" }]
            })
        );
    }

    #[test]
    fn requests_without_a_version_header_send_only_the_key_header() {
        let llm = build(&[]).unwrap().unwrap();
        let request = llm.request(&json!({})).build().unwrap();
        let mut names: Vec<&str> = request.headers().keys().map(|k| k.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["content-type", "x-test-key"]);
    }
}
