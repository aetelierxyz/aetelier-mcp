use anyhow::{bail, Context, Result};
use reqwest::RequestBuilder;
use serde::Serialize;
use serde_json::{json, Value};

use crate::error::BackendError;
use crate::retry::Retry;
use crate::url::id_seg;

pub const ENDPOINTS_PATH: &str = "/v1/endpoints";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalMode {
    Replay,
    Live,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ReplayWindow {
    pub t0_us: u64,
    pub t1_us: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CreateEndpoint {
    pub source_swarm_id: String,
    pub mode: SignalMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay: Option<ReplayWindow>,
}

pub fn endpoint_path(endpoint_id: &str) -> Result<String> {
    let seg = id_seg(endpoint_id)?;
    Ok(format!("{ENDPOINTS_PATH}/{seg}"))
}

pub const STREAM_SUBPROTOCOL: &str = "aetelier.signals.v1";

pub fn stream_url(signals_base: &str, stream_path: &str) -> Result<String> {
    if !stream_path.starts_with('/') {
        bail!("stream path {stream_path:?} does not start with /");
    }
    let base = signals_base.trim_end_matches('/');
    let socket_base = if let Some(host) = base.strip_prefix("https://") {
        format!("wss://{host}")
    } else if let Some(host) = base.strip_prefix("http://") {
        format!("ws://{host}")
    } else {
        bail!("signals URL {base:?} does not start with https:// or http://");
    };
    Ok(format!("{socket_base}{stream_path}"))
}

pub fn add_stream_connection(signals_base: &str, endpoint: &mut Value) {
    let Some(path) = endpoint.get("stream_path").and_then(Value::as_str) else {
        return;
    };
    let stream = match stream_url(signals_base, path) {
        Ok(url) => json!({
            "url": url,
            "subprotocol": STREAM_SUBPROTOCOL,
            "authorization": "Bearer <API key>",
            "resume": "?since_seq=<last seq>",
        }),
        Err(error) => json!({ "error": error.to_string() }),
    };
    if let Some(fields) = endpoint.as_object_mut() {
        fields.insert("stream".into(), stream);
    }
}

pub fn add_stream_connections(signals_base: &str, list: &mut Value) {
    if let Some(endpoints) = list.get_mut("endpoints").and_then(Value::as_array_mut) {
        for endpoint in endpoints {
            add_stream_connection(signals_base, endpoint);
        }
    }
}

#[derive(Clone)]
pub struct SignalsClient {
    base: String,
    token: String,
    http: reqwest::Client,
    retry: Retry,
}

impl SignalsClient {
    pub fn new(base: &str, token: &str) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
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

    pub async fn create(&self, body: &CreateEndpoint) -> Result<Value> {
        self.send(self.create_request(body), false).await
    }

    pub async fn list(&self) -> Result<Value> {
        self.send(self.list_request(), true).await
    }

    pub async fn get(&self, endpoint_id: &str) -> Result<Value> {
        self.send(self.get_request(endpoint_id)?, true).await
    }

    pub async fn delete(&self, endpoint_id: &str) -> Result<Value> {
        self.send(self.delete_request(endpoint_id)?, false).await
    }

    pub async fn pause(&self, endpoint_id: &str) -> Result<Value> {
        self.send(self.action_request(endpoint_id, "pause")?, false)
            .await
    }

    pub async fn resume(&self, endpoint_id: &str) -> Result<Value> {
        self.send(self.action_request(endpoint_id, "resume")?, false)
            .await
    }

    pub(crate) fn create_request(&self, body: &CreateEndpoint) -> RequestBuilder {
        self.http
            .post(self.url(ENDPOINTS_PATH))
            .bearer_auth(&self.token)
            .json(body)
    }

    pub(crate) fn list_request(&self) -> RequestBuilder {
        self.http
            .get(self.url(ENDPOINTS_PATH))
            .bearer_auth(&self.token)
    }

    pub(crate) fn get_request(&self, endpoint_id: &str) -> Result<RequestBuilder> {
        Ok(self
            .http
            .get(self.url(&endpoint_path(endpoint_id)?))
            .bearer_auth(&self.token))
    }

    pub(crate) fn delete_request(&self, endpoint_id: &str) -> Result<RequestBuilder> {
        Ok(self
            .http
            .delete(self.url(&endpoint_path(endpoint_id)?))
            .bearer_auth(&self.token))
    }

    pub(crate) fn action_request(&self, endpoint_id: &str, action: &str) -> Result<RequestBuilder> {
        let path = format!("{}/{action}", endpoint_path(endpoint_id)?);
        Ok(self.http.post(self.url(&path)).bearer_auth(&self.token))
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    async fn send(&self, req: RequestBuilder, idempotent: bool) -> Result<Value> {
        let resp = if idempotent {
            self.retry.idempotent(req).await
        } else {
            self.retry.mutating(req).await
        }
        .context("no answer from the signals service")?;
        if !resp.status().is_success() {
            return Err(BackendError::from_response("signals", resp).await.into());
        }
        let text = resp.text().await.unwrap_or_default();
        serde_json::from_str(&text).context("parse signals response")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::AUTHORIZATION;
    use reqwest::Method;
    use serde_json::json;

    const ID: &str = "3f1c2b9e-0d7a-4c55-9a51-6c0f4a8e2d11";

    fn client() -> SignalsClient {
        SignalsClient::new("http://svc.test/", "key-1")
    }

    fn replay() -> CreateEndpoint {
        CreateEndpoint {
            source_swarm_id: ID.into(),
            mode: SignalMode::Replay,
            replay: Some(ReplayWindow {
                t0_us: 1_000_000,
                t1_us: 2_000_000,
            }),
        }
    }

    #[test]
    fn every_request_carries_the_bearer_and_targets_its_endpoint_path() {
        let c = client();
        let endpoint = format!("http://svc.test/v1/endpoints/{ID}");
        let pause = format!("{endpoint}/pause");
        let resume = format!("{endpoint}/resume");
        for (request, method, url) in [
            (
                c.create_request(&replay()),
                Method::POST,
                "http://svc.test/v1/endpoints",
            ),
            (
                c.list_request(),
                Method::GET,
                "http://svc.test/v1/endpoints",
            ),
            (c.get_request(ID).unwrap(), Method::GET, endpoint.as_str()),
            (
                c.delete_request(ID).unwrap(),
                Method::DELETE,
                endpoint.as_str(),
            ),
            (
                c.action_request(ID, "pause").unwrap(),
                Method::POST,
                pause.as_str(),
            ),
            (
                c.action_request(ID, "resume").unwrap(),
                Method::POST,
                resume.as_str(),
            ),
        ] {
            let request = request.build().unwrap();
            assert_eq!(request.method(), method);
            assert_eq!(request.url().as_str(), url);
            assert_eq!(request.headers()[AUTHORIZATION], "Bearer key-1");
        }
    }

    #[test]
    fn a_replay_body_carries_its_window() {
        let request = client().create_request(&replay()).build().unwrap();
        let body: Value =
            serde_json::from_slice(request.body().and_then(|b| b.as_bytes()).unwrap()).unwrap();
        assert_eq!(
            body,
            json!({
                "source_swarm_id": ID,
                "mode": "replay",
                "replay": {"t0_us": 1_000_000, "t1_us": 2_000_000},
            })
        );
    }

    #[test]
    fn a_live_body_has_no_replay_window() {
        let live = CreateEndpoint {
            source_swarm_id: ID.into(),
            mode: SignalMode::Live,
            replay: None,
        };
        assert_eq!(
            serde_json::to_value(&live).unwrap(),
            json!({"source_swarm_id": ID, "mode": "live"})
        );
    }

    #[test]
    fn an_endpoint_id_that_is_not_one_path_segment_is_refused_before_any_request() {
        let c = client();
        for id in ["", "..", "a/b", "../v1/endpoints", "a?b"] {
            assert!(c.get_request(id).is_err(), "{id}");
            assert!(c.delete_request(id).is_err(), "{id}");
            assert!(c.action_request(id, "pause").is_err(), "{id}");
            assert!(c.action_request(id, "resume").is_err(), "{id}");
        }
    }

    #[test]
    fn a_caller_token_replaces_the_configured_one() {
        let request = client().with_token("key-2").list_request().build().unwrap();
        assert_eq!(request.headers()[AUTHORIZATION], "Bearer key-2");
    }

    #[test]
    fn an_https_base_gives_a_wss_url_and_an_http_base_a_ws_url() {
        let path = format!("/v1/endpoints/{ID}/stream");
        assert_eq!(
            stream_url("https://signals.aetelier.xyz/", &path).unwrap(),
            format!("wss://signals.aetelier.xyz{path}")
        );
        assert_eq!(
            stream_url("http://127.0.0.1:8240", &path).unwrap(),
            format!("ws://127.0.0.1:8240{path}")
        );
    }

    #[test]
    fn a_base_without_an_http_scheme_or_a_relative_stream_path_is_refused() {
        let path = "/v1/endpoints/x/stream";
        assert!(stream_url("signals.aetelier.xyz", path).is_err());
        assert!(stream_url("ftp://signals.aetelier.xyz", path).is_err());
        assert!(stream_url("https://signals.aetelier.xyz", "v1/endpoints/x/stream").is_err());
    }

    #[test]
    fn an_endpoint_gets_its_stream_connection() {
        let mut endpoint = json!({
            "endpoint_id": ID,
            "stream_path": format!("/v1/endpoints/{ID}/stream"),
        });
        add_stream_connection("https://signals.aetelier.xyz", &mut endpoint);
        assert_eq!(
            endpoint["stream"],
            json!({
                "url": format!("wss://signals.aetelier.xyz/v1/endpoints/{ID}/stream"),
                "subprotocol": "aetelier.signals.v1",
                "authorization": "Bearer <API key>",
                "resume": "?since_seq=<last seq>",
            })
        );
    }

    #[test]
    fn an_endpoint_without_a_stream_path_is_left_as_is() {
        let mut endpoint = json!({"endpoint_id": ID});
        add_stream_connection("https://signals.aetelier.xyz", &mut endpoint);
        assert_eq!(endpoint, json!({"endpoint_id": ID}));
    }

    #[test]
    fn a_bad_signals_url_is_reported_in_place_of_the_connection() {
        let mut endpoint = json!({"stream_path": "/v1/endpoints/x/stream"});
        add_stream_connection("signals.aetelier.xyz", &mut endpoint);
        assert!(endpoint["stream"]["error"].as_str().is_some());
        assert!(endpoint["stream"].get("url").is_none());
    }

    #[test]
    fn every_listed_endpoint_gets_its_stream_connection() {
        let mut list = json!({
            "endpoints": [
                {"stream_path": "/v1/endpoints/a/stream"},
                {"stream_path": "/v1/endpoints/b/stream"},
            ],
            "unreadable": [],
        });
        add_stream_connections("https://signals.aetelier.xyz", &mut list);
        for (i, id) in ["a", "b"].iter().enumerate() {
            assert_eq!(
                list["endpoints"][i]["stream"]["url"],
                format!("wss://signals.aetelier.xyz/v1/endpoints/{id}/stream")
            );
        }
        assert_eq!(list["unreadable"], json!([]));
    }
}
