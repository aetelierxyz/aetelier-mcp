use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};

use crate::clarion::shell_word;
use crate::error::{BackendError, MissingApiKey};
use crate::retry::Retry;

pub const CATALOG_PATH: &str = "/api/payments/catalog";
pub const STATUS_PATH: &str = "/payments/topup/status";
pub const ENTITLEMENTS_PATH: &str = "/api/payments/entitlements";
pub const LIMITS_PATH: &str = "/api/payments/limits";
pub const TOPUPS_PATH: &str = "/api/payments/topups";
pub const LEDGER_PATH: &str = "/api/payments/ledger";
pub const RATE_KEYS: [&str; 4] = ["tokens_per_usd", "action_rates", "bundles", "signup_grant"];
pub const TOPUP_STATES: [&str; 5] = ["open", "expired", "settling", "settled", "failed"];
pub const TOPUPS_LIMIT_MAX: u32 = 100;
pub const HISTORY_LIMIT_MAX: u32 = 200;
pub const CLI_TAG: &str = "v0.0.4";
pub const LEDGER_REPO: &str = "aetelierxyz/aetelier-ledger";
pub const USDC_MINT: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
pub const NOT_PERFORMED: &str = "not_performed";
pub const LOCAL_ONLY: &str = "buying_is_local_only";
pub const NOTE: &str = "This server does not buy units. Buying through MCP only happens locally, where the agent's own wallet key lives: run cli_steps on that machine. A security decision by the Aetelier team: Aetelier hosts no wallet keys.";
pub const LINKS: [&str; 2] = [
    "https://aetelier.xyz/docs/agents/pay/",
    "https://aetelier.xyz/docs/pricing/#buy-a-bundle",
];
const SKU_MAX_LEN: usize = 64;
const MEMO_MAX_LEN: usize = 64;
const MESSAGE_MAX_CHARS: usize = 300;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CliStep {
    pub step: String,
    pub run: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BuyGuidance {
    pub purchase: &'static str,
    pub reason: &'static str,
    pub note: &'static str,
    pub sku: String,
    pub bundle: Value,
    pub payment_terms: Value,
    pub topup_status: Value,
    pub cli_steps: Vec<CliStep>,
    pub links: [&'static str; 2],
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SkuError {
    pub ok: bool,
    pub error: String,
    pub purchase: &'static str,
    pub reason: &'static str,
    pub note: &'static str,
    pub valid_skus: Value,
    pub links: [&'static str; 2],
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum BuyReply {
    Guidance(BuyGuidance),
    SkuError(SkuError),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TopupsQuery {
    pub state: Option<String>,
    pub limit: Option<u32>,
    pub before: Option<String>,
    pub signature: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoryQuery {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountRead {
    Balance,
    Limits,
    Receipt(String),
    Topups(TopupsQuery),
    History(HistoryQuery),
}

pub type Query = Vec<(&'static str, String)>;

impl AccountRead {
    pub fn target(&self) -> Result<(String, Query)> {
        Ok(match self {
            Self::Balance => (ENTITLEMENTS_PATH.to_owned(), Query::new()),
            Self::Limits => (LIMITS_PATH.to_owned(), Query::new()),
            Self::Receipt(memo) => (receipt_path(memo)?, Query::new()),
            Self::Topups(query) => (TOPUPS_PATH.to_owned(), topups_query(query)?),
            Self::History(query) => (LEDGER_PATH.to_owned(), history_query(query)?),
        })
    }
}

pub fn is_memo(memo: &str) -> bool {
    !memo.is_empty()
        && memo.len() <= MEMO_MAX_LEN
        && memo
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub fn receipt_path(memo: &str) -> Result<String> {
    let memo = memo.trim();
    if !is_memo(memo) {
        bail!(
            "invalid memo: 1 to {MEMO_MAX_LEN} characters of [A-Za-z0-9_-], as aetelier-ledger-cli buy prints it on its memo: line"
        );
    }
    Ok(format!("{TOPUPS_PATH}/{memo}"))
}

pub fn topups_query(query: &TopupsQuery) -> Result<Query> {
    let mut pairs = Query::new();
    if let Some(state) = given(query.state.as_deref()) {
        if !TOPUP_STATES.contains(&state) {
            bail!("invalid state: one of {}", TOPUP_STATES.join(", "));
        }
        pairs.push(("state", state.to_owned()));
    }
    if let Some(limit) = checked_limit(query.limit, TOPUPS_LIMIT_MAX)? {
        pairs.push(("limit", limit.to_string()));
    }
    if let Some(before) = given(query.before.as_deref()) {
        pairs.push(("before", before.to_owned()));
    }
    if let Some(signature) = given(query.signature.as_deref()) {
        pairs.push(("signature", signature.to_owned()));
    }
    Ok(pairs)
}

pub fn history_query(query: &HistoryQuery) -> Result<Query> {
    let mut pairs = Query::new();
    if let Some(limit) = checked_limit(query.limit, HISTORY_LIMIT_MAX)? {
        pairs.push(("limit", limit.to_string()));
    }
    if let Some(offset) = query.offset {
        pairs.push(("offset", offset.to_string()));
    }
    Ok(pairs)
}

fn given(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn checked_limit(limit: Option<u32>, max: u32) -> Result<Option<u32>> {
    match limit {
        Some(limit) if !(1..=max).contains(&limit) => bail!("invalid limit {limit}: 1 to {max}"),
        limit => Ok(limit),
    }
}

pub fn refusal(error: &anyhow::Error) -> Value {
    let Some(backend) = error.downcast_ref::<BackendError>() else {
        return json!({ "ok": false, "error": error.to_string() });
    };
    let status = backend.status;
    backend.refusal(match served_message(&backend.message) {
        Some(message) => format!("payments answered HTTP {status}: {message}"),
        None => format!("payments answered HTTP {status}"),
    })
}

fn served_message(message: &str) -> Option<String> {
    let message = message.trim();
    if message.is_empty() || serde_json::from_str::<Value>(message).is_ok() {
        return None;
    }
    Some(message.chars().take(MESSAGE_MAX_CHARS).collect())
}

pub fn served(result: Result<Value>) -> Value {
    result.unwrap_or_else(|error| refusal(&error))
}

pub fn rates(catalog: Result<Value>) -> Value {
    let catalog = match catalog {
        Ok(catalog) => catalog,
        Err(error) => return refusal(&error),
    };
    let mut reply = serde_json::Map::new();
    reply.insert("ok".into(), Value::Bool(true));
    for key in RATE_KEYS {
        reply.insert(key.into(), catalog.get(key).cloned().unwrap_or(Value::Null));
    }
    Value::Object(reply)
}

pub fn pricing(catalog: Result<Value>, status: Result<Value>) -> Value {
    json!({ "catalog": served(catalog), "topup_status": served(status) })
}

#[derive(Clone)]
pub struct PaymentsClient {
    base: String,
    token: String,
    http: reqwest::Client,
    retry: Retry,
}

impl PaymentsClient {
    pub fn new(base: &str) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base: base.trim_end_matches('/').to_string(),
            token: String::new(),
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

    fn request(&self, path: &str) -> reqwest::RequestBuilder {
        self.http.get(format!("{}{}", self.base, path))
    }

    pub(crate) fn catalog_request(&self) -> reqwest::RequestBuilder {
        self.request(CATALOG_PATH)
    }

    pub(crate) fn status_request(&self) -> reqwest::RequestBuilder {
        self.request(STATUS_PATH)
    }

    pub(crate) fn account_request(&self, read: &AccountRead) -> Result<reqwest::RequestBuilder> {
        let (path, query) = read.target()?;
        if self.token.is_empty() {
            return Err(MissingApiKey.into());
        }
        Ok(self.request(&path).query(&query).bearer_auth(&self.token))
    }

    pub async fn catalog(&self) -> Result<Value> {
        self.get(self.catalog_request()).await
    }

    pub async fn topup_status(&self) -> Result<Value> {
        self.get(self.status_request()).await
    }

    pub async fn rates(&self) -> Value {
        rates(self.catalog().await)
    }

    pub async fn pricing(&self) -> Value {
        let (catalog, status) = tokio::join!(self.catalog(), self.topup_status());
        pricing(catalog, status)
    }

    pub async fn account(&self, read: &AccountRead) -> Result<Value> {
        self.get(self.account_request(read)?).await
    }

    pub async fn buy_guidance(&self, sku: &str) -> BuyReply {
        let (catalog, status) = tokio::join!(self.catalog(), self.topup_status());
        buy_guidance(sku, &catalog, &status)
    }

    async fn get(&self, request: reqwest::RequestBuilder) -> Result<Value> {
        let resp = self
            .retry
            .idempotent(request)
            .await
            .context("payments unreachable")?;
        if !resp.status().is_success() {
            return Err(BackendError::from_response("payments", resp).await.into());
        }
        let text = resp.text().await.unwrap_or_default();
        serde_json::from_str(&text).context("payments answered with invalid JSON")
    }
}

pub fn is_sku(sku: &str) -> bool {
    !sku.is_empty()
        && sku.len() <= SKU_MAX_LEN
        && sku
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub fn buy_guidance(sku: &str, catalog: &Result<Value>, status: &Result<Value>) -> BuyReply {
    let sku = sku.trim();
    let bundles = match bundles(catalog) {
        Ok(bundles) => bundles,
        Err(reason) if is_sku(sku) => return guidance(sku, unavailable(reason), status),
        Err(reason) => return sku_error(invalid(sku), unavailable(reason)),
    };
    let valid: Vec<&str> = bundles
        .iter()
        .filter_map(|bundle| bundle["sku"].as_str())
        .filter(|listed| is_sku(listed))
        .collect();
    match bundles
        .iter()
        .find(|bundle| bundle["sku"].as_str() == Some(sku))
    {
        Some(found) if is_sku(sku) => guidance(
            sku,
            json!({
                "kind": found["kind"],
                "units": found["units"],
                "price_usdc": found["price_usdc"],
            }),
            status,
        ),
        Some(_) => sku_error(invalid(sku), json!(valid)),
        None => sku_error(
            format!("unknown sku {sku:?}: valid skus are {}", valid.join(", ")),
            json!(valid),
        ),
    }
}

fn guidance(sku: &str, bundle: Value, status: &Result<Value>) -> BuyReply {
    let (payment_terms, topup_status) = match status {
        Ok(status) => (
            match &status["payment"] {
                terms @ Value::Object(_) => terms.clone(),
                _ => unavailable(format!(
                    "the status carries no payment terms (status: {})",
                    status["status"].as_str().unwrap_or("missing")
                )),
            },
            json!({ "status": status["status"], "network": status["network"] }),
        ),
        Err(error) => (unavailable(reason(error)), unavailable(reason(error))),
    };
    BuyReply::Guidance(BuyGuidance {
        purchase: NOT_PERFORMED,
        reason: LOCAL_ONLY,
        note: NOTE,
        sku: sku.to_owned(),
        bundle,
        payment_terms,
        topup_status,
        cli_steps: cli_steps(sku),
        links: LINKS,
    })
}

fn sku_error(error: String, valid_skus: Value) -> BuyReply {
    BuyReply::SkuError(SkuError {
        ok: false,
        error,
        purchase: NOT_PERFORMED,
        reason: LOCAL_ONLY,
        note: NOTE,
        valid_skus,
        links: LINKS,
    })
}

fn invalid(sku: &str) -> String {
    format!(
        "invalid sku {sku:?}: 1 to {SKU_MAX_LEN} characters of [A-Za-z0-9_-], such as data_5000"
    )
}

pub fn cli_steps(sku: &str) -> Vec<CliStep> {
    let step = |text: String, run: &[&str]| CliStep {
        step: text,
        run: run.iter().map(|command| command.to_string()).collect(),
    };
    let tarball = "aetelier-ledger-cli-$tag-$target";
    vec![
        step(
            format!(
                "Install aetelier-ledger-cli {CLI_TAG} on the agent's machine, checking its checksum and build provenance. Run every step there, in order, in one bash or zsh shell. Needs gh signed in to GitHub. Set target to aarch64-apple-darwin, x86_64-unknown-linux-musl or aarch64-unknown-linux-musl; ~/.local/bin must be on PATH. On Linux without shasum, run sha256sum -c SHA256SUMS --ignore-missing instead."
            ),
            &[
                "cd \"$(mktemp -d)\"",
                &format!("tag={CLI_TAG}"),
                "target=aarch64-apple-darwin",
                &format!(
                    "gh release download \"$tag\" -R {LEDGER_REPO} -p \"{tarball}.tar.gz\" -p SHA256SUMS"
                ),
                "shasum -a 256 -c SHA256SUMS --ignore-missing",
                &format!(
                    "gh attestation verify \"{tarball}.tar.gz\" -R {LEDGER_REPO} --signer-workflow {LEDGER_REPO}/.github/workflows/release.yml --source-ref \"refs/tags/$tag\""
                ),
                &format!("tar -xzf \"{tarball}.tar.gz\""),
                "mkdir -p ~/.local/bin",
                &format!("install -m 0755 \"{tarball}/aetelier-ledger-cli\" ~/.local/bin/"),
            ],
        ),
        step(
            "Create the payer keypair. keygen writes it with mode 0600, never overwrites a file and prints its address. The file controls the wallet's USDC: keep it out of logs and prompts, and back it up.".into(),
            &[
                "mkdir -p ~/.config/aetelier",
                "aetelier-ledger-cli keygen ~/.config/aetelier/payer.json",
            ],
        ),
        step(
            format!(
                "Fund the printed address with USDC on Solana mainnet, mint {USDC_MINT}: at least the bundle's price_usdc, and only what the agent may spend. It needs no SOL. address shows the usdc_balance that arrived."
            ),
            &[
                "export AETELIER_PAYER_KEYPAIR=~/.config/aetelier/payer.json AETELIER_NETWORK=mainnet",
                "aetelier-ledger-cli address",
            ],
        ),
        step(
            "Set AETELIER_API_KEY to this agent's own API key, minted after its account's email was verified. read -rs reads it without echo and keeps it out of the shell history.".into(),
            &["read -rs AETELIER_API_KEY && export AETELIER_API_KEY"],
        ),
        step(
            "Read the limits. Buy only when topup_allowed is true, remaining_usdc covers price_usdc, open_intents is below open_intents_limit and prepares_left is above 0.".into(),
            &["aetelier-ledger-cli limits"],
        ),
        step(
            "Buy without a prompt; exit 0 means settled and credited. Keep stderr: its memo: line names the top-up. On exit 5, do not buy again: run aetelier-ledger-cli receipt <memo> --wait 180. The agent recipe in links lists every exit code.".into(),
            &[
                "mkdir -p ~/.local/state/aetelier",
                &format!(
                    "aetelier-ledger-cli buy {} --network mainnet --yes --wait 180 2> ~/.local/state/aetelier/buy.err",
                    shell_word(sku)
                ),
            ],
        ),
    ]
}

fn bundles(catalog: &Result<Value>) -> Result<&[Value], String> {
    match catalog {
        Ok(catalog) => match catalog["bundles"].as_array() {
            Some(bundles) if !bundles.is_empty() => Ok(bundles.as_slice()),
            _ => Err("the catalog lists no bundles".into()),
        },
        Err(error) => Err(reason(error)),
    }
}

fn reason(error: &anyhow::Error) -> String {
    match error.downcast_ref::<BackendError>() {
        Some(backend) => format!("payments answered {}", backend.status),
        None => error.to_string(),
    }
}

fn unavailable(reason: String) -> Value {
    json!({ "unavailable": reason })
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::AUTHORIZATION;

    const MAINNET: &str = "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp";

    fn catalog() -> Value {
        json!({
            "tokens_per_usd": 100,
            "bundles": [
                { "sku": "data_100", "kind": "data", "units": 100, "price_atomic": 1000000, "price_usdc": "1.0" },
                { "sku": "compute_1000", "kind": "compute", "units": 1000, "price_atomic": 10000000, "price_usdc": "10.0" }
            ],
            "plans": []
        })
    }

    fn status() -> Value {
        json!({
            "service": "topup",
            "status": "operational",
            "network": MAINNET,
            "payment": {
                "x402Version": 2,
                "scheme": "exact",
                "network": MAINNET,
                "asset": USDC_MINT,
                "payTo": "74voCLtQkUTUU51pKC3zf38wCmbnE6rNmt284pWGsFNf",
                "payToTokenAccount": "GKJmKAryG2nZEDVNz99CkM4LZwP5JAeGARq1zo5NBQHg",
                "feePayer": "facilitator",
                "maxTimeoutSeconds": 25,
                "prepare": "/api/payments/topup/{sku}/prepare",
                "submit": "/api/payments/topup/{sku}",
                "receipt": "/api/payments/topups/{memo}",
                "list": "/api/payments/topups"
            }
        })
    }

    fn down() -> Result<Value> {
        Err(anyhow::anyhow!("connection refused").context("payments unreachable"))
    }

    fn expect_guidance(reply: BuyReply) -> BuyGuidance {
        match reply {
            BuyReply::Guidance(guidance) => guidance,
            BuyReply::SkuError(error) => panic!("{}", error.error),
        }
    }

    fn expect_error(reply: BuyReply) -> SkuError {
        match reply {
            BuyReply::SkuError(error) => error,
            BuyReply::Guidance(guidance) => panic!("guidance for {}", guidance.sku),
        }
    }

    fn sorted_keys(value: &Value) -> Vec<&str> {
        let mut keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys
    }

    fn commands(guidance: &BuyGuidance) -> Vec<&str> {
        guidance
            .cli_steps
            .iter()
            .flat_map(|step| step.run.iter().map(String::as_str))
            .collect()
    }

    #[test]
    fn a_known_sku_returns_its_bundle_the_served_terms_and_the_cli_steps_without_buying() {
        let g = expect_guidance(buy_guidance(
            " compute_1000 ",
            &Ok(catalog()),
            &Ok(status()),
        ));
        assert_eq!(g.purchase, "not_performed");
        assert_eq!(g.reason, "buying_is_local_only");
        assert_eq!(g.note, NOTE);
        assert_eq!(g.sku, "compute_1000");
        assert_eq!(
            g.bundle,
            json!({ "kind": "compute", "units": 1000, "price_usdc": "10.0" })
        );
        assert_eq!(g.payment_terms, status()["payment"]);
        assert_eq!(
            g.topup_status,
            json!({ "status": "operational", "network": MAINNET })
        );
        assert_eq!(
            g.links,
            [
                "https://aetelier.xyz/docs/agents/pay/",
                "https://aetelier.xyz/docs/pricing/#buy-a-bundle"
            ]
        );
        assert_eq!(
            commands(&g),
            [
                "cd \"$(mktemp -d)\"",
                "tag=v0.0.4",
                "target=aarch64-apple-darwin",
                "gh release download \"$tag\" -R aetelierxyz/aetelier-ledger -p \"aetelier-ledger-cli-$tag-$target.tar.gz\" -p SHA256SUMS",
                "shasum -a 256 -c SHA256SUMS --ignore-missing",
                "gh attestation verify \"aetelier-ledger-cli-$tag-$target.tar.gz\" -R aetelierxyz/aetelier-ledger --signer-workflow aetelierxyz/aetelier-ledger/.github/workflows/release.yml --source-ref \"refs/tags/$tag\"",
                "tar -xzf \"aetelier-ledger-cli-$tag-$target.tar.gz\"",
                "mkdir -p ~/.local/bin",
                "install -m 0755 \"aetelier-ledger-cli-$tag-$target/aetelier-ledger-cli\" ~/.local/bin/",
                "mkdir -p ~/.config/aetelier",
                "aetelier-ledger-cli keygen ~/.config/aetelier/payer.json",
                "export AETELIER_PAYER_KEYPAIR=~/.config/aetelier/payer.json AETELIER_NETWORK=mainnet",
                "aetelier-ledger-cli address",
                "read -rs AETELIER_API_KEY && export AETELIER_API_KEY",
                "aetelier-ledger-cli limits",
                "mkdir -p ~/.local/state/aetelier",
                "aetelier-ledger-cli buy compute_1000 --network mainnet --yes --wait 180 2> ~/.local/state/aetelier/buy.err",
            ]
        );
        assert!(g.cli_steps[2].step.contains(USDC_MINT));
        assert!(g.cli_steps[2].step.contains("Solana mainnet"));
    }

    #[test]
    fn the_reply_serializes_with_the_fields_an_agent_reads() {
        let v =
            serde_json::to_value(buy_guidance("data_100", &Ok(catalog()), &Ok(status()))).unwrap();
        assert_eq!(
            sorted_keys(&v),
            [
                "bundle",
                "cli_steps",
                "links",
                "note",
                "payment_terms",
                "purchase",
                "reason",
                "sku",
                "topup_status"
            ]
        );
        assert_eq!(v["purchase"], "not_performed");
        assert_eq!(v["reason"], "buying_is_local_only");
        assert_eq!(v["payment_terms"]["payTo"], status()["payment"]["payTo"]);
        assert_eq!(v["cli_steps"].as_array().map(Vec::len), Some(6));
        assert!(v["cli_steps"][0]["run"].is_array());
    }

    #[test]
    fn the_cli_steps_parse_as_one_shell_script() {
        let script = cli_steps("data_100")
            .iter()
            .flat_map(|step| step.run.clone())
            .collect::<Vec<_>>()
            .join("\n");
        let status = std::process::Command::new("sh")
            .arg("-n")
            .arg("-c")
            .arg(&script)
            .status()
            .unwrap();
        assert!(status.success(), "{script}");
    }

    #[test]
    fn an_unknown_sku_is_an_error_that_names_the_valid_skus_and_keeps_the_note() {
        let expected = json!({
            "ok": false,
            "error": "unknown sku \"data_7\": valid skus are data_100, compute_1000",
            "purchase": "not_performed",
            "reason": "buying_is_local_only",
            "note": NOTE,
            "valid_skus": ["data_100", "compute_1000"],
            "links": LINKS,
        });
        for served in [Ok(status()), down()] {
            let reply = buy_guidance("data_7", &Ok(catalog()), &served);
            assert_eq!(serde_json::to_value(reply).unwrap(), expected);
        }
        for sku in ["data-100", "data 100", "$(id)"] {
            let error = expect_error(buy_guidance(sku, &Ok(catalog()), &Ok(status())));
            assert_eq!(
                error.error,
                format!("unknown sku {sku:?}: valid skus are data_100, compute_1000")
            );
            assert_eq!(error.valid_skus, json!(["data_100", "compute_1000"]));
            assert_eq!(error.note, NOTE);
        }
    }

    #[test]
    fn payments_down_still_returns_the_note_and_the_cli_steps_with_the_terms_marked_unavailable() {
        let g = expect_guidance(buy_guidance("data_100", &down(), &down()));
        assert_eq!(g.purchase, "not_performed");
        assert_eq!(g.reason, "buying_is_local_only");
        assert_eq!(g.note, NOTE);
        for field in [&g.bundle, &g.payment_terms, &g.topup_status] {
            assert_eq!(field, &json!({ "unavailable": "payments unreachable" }));
        }
        assert_eq!(
            commands(&g).last().copied(),
            Some("aetelier-ledger-cli buy data_100 --network mainnet --yes --wait 180 2> ~/.local/state/aetelier/buy.err")
        );
        assert_eq!(g.cli_steps, cli_steps("data_100"));
    }

    #[test]
    fn an_error_status_marks_the_terms_unavailable_and_keeps_the_bundle() {
        let failing: Result<Value> =
            Err(BackendError::from_body("payments", 503, "upstream draining").into());
        let g = expect_guidance(buy_guidance("data_100", &Ok(catalog()), &failing));
        assert_eq!(
            g.bundle,
            json!({ "kind": "data", "units": 100, "price_usdc": "1.0" })
        );
        assert_eq!(
            g.payment_terms,
            json!({ "unavailable": "payments answered 503" })
        );
        assert_eq!(
            g.topup_status,
            json!({ "unavailable": "payments answered 503" })
        );
    }

    #[test]
    fn a_status_without_payment_terms_is_kept_and_named_in_the_terms() {
        for served in ["disabled", "degraded"] {
            let without_terms = json!({ "service": "topup", "status": served });
            let g = expect_guidance(buy_guidance("data_100", &Ok(catalog()), &Ok(without_terms)));
            assert_eq!(g.topup_status, json!({ "status": served, "network": null }));
            assert_eq!(
                g.payment_terms,
                json!({
                    "unavailable": format!("the status carries no payment terms (status: {served})")
                })
            );
        }
        let g = expect_guidance(buy_guidance("data_100", &Ok(catalog()), &Ok(json!({}))));
        assert_eq!(
            g.payment_terms,
            json!({ "unavailable": "the status carries no payment terms (status: missing)" })
        );
        let empty = json!({ "bundles": [] });
        let g = expect_guidance(buy_guidance("data_100", &Ok(empty), &Ok(status())));
        assert_eq!(
            g.bundle,
            json!({ "unavailable": "the catalog lists no bundles" })
        );
    }

    #[test]
    fn a_sku_that_could_reach_a_shell_is_an_error_that_keeps_the_note_when_the_catalog_cannot_check_it(
    ) {
        let long = "x".repeat(65);
        for sku in [
            "",
            " ",
            "data_100; rm -rf ~",
            "$(id)",
            "a b",
            "`id`",
            long.as_str(),
        ] {
            let error = expect_error(buy_guidance(sku, &down(), &down()));
            assert!(error.error.starts_with("invalid sku"), "{sku:?}");
            assert!(!error.ok);
            assert_eq!(error.purchase, "not_performed");
            assert_eq!(error.reason, "buying_is_local_only");
            assert_eq!(error.note, NOTE);
            assert_eq!(
                error.valid_skus,
                json!({ "unavailable": "payments unreachable" })
            );
            assert_eq!(error.links, LINKS);
        }
        let empty = json!({ "bundles": [] });
        let error = expect_error(buy_guidance("a b", &Ok(empty), &Ok(status())));
        assert_eq!(
            error.valid_skus,
            json!({ "unavailable": "the catalog lists no bundles" })
        );
        assert_eq!(
            sorted_keys(&serde_json::to_value(&error).unwrap()),
            [
                "error",
                "links",
                "note",
                "ok",
                "purchase",
                "reason",
                "valid_skus"
            ]
        );
        assert!(is_sku("data_25000") && is_sku("compute_100") && is_sku(&"x".repeat(64)));
    }

    #[test]
    fn requests_carry_no_bearer_from_the_builder_or_the_client_defaults() {
        let client = PaymentsClient::new("https://aetelier.xyz/");
        assert!(
            format!("{:?}", client.http).contains(r#"default_headers: {"accept": "*/*"}"#),
            "the payments client holds a default header other than accept"
        );
        for (request, url) in [
            (
                client.catalog_request(),
                "https://aetelier.xyz/api/payments/catalog",
            ),
            (
                client.status_request(),
                "https://aetelier.xyz/payments/topup/status",
            ),
        ] {
            let request = request.build().unwrap();
            assert_eq!(request.method(), reqwest::Method::GET);
            assert_eq!(request.url().as_str(), url);
            assert!(request.headers().get(AUTHORIZATION).is_none());
            assert!(request.body().is_none());
        }
    }

    const MEMO: &str = "00000000000040008000000000000001";

    fn reads() -> Vec<(AccountRead, String)> {
        vec![
            (
                AccountRead::Balance,
                "https://aetelier.xyz/api/payments/entitlements".into(),
            ),
            (
                AccountRead::Limits,
                "https://aetelier.xyz/api/payments/limits".into(),
            ),
            (
                AccountRead::Receipt(MEMO.into()),
                format!("https://aetelier.xyz/api/payments/topups/{MEMO}"),
            ),
            (
                AccountRead::Topups(TopupsQuery::default()),
                "https://aetelier.xyz/api/payments/topups".into(),
            ),
            (
                AccountRead::History(HistoryQuery::default()),
                "https://aetelier.xyz/api/payments/ledger".into(),
            ),
        ]
    }

    fn url(read: AccountRead) -> String {
        PaymentsClient::new("https://aetelier.xyz")
            .with_token("k")
            .account_request(&read)
            .unwrap()
            .build()
            .unwrap()
            .url()
            .to_string()
    }

    fn refused(read: AccountRead) -> String {
        PaymentsClient::new("https://aetelier.xyz")
            .with_token("k")
            .account_request(&read)
            .unwrap_err()
            .to_string()
    }

    fn topups(state: Option<&str>, limit: Option<u32>) -> AccountRead {
        AccountRead::Topups(TopupsQuery {
            state: state.map(str::to_owned),
            limit,
            ..TopupsQuery::default()
        })
    }

    fn history(limit: Option<u32>, offset: Option<u32>) -> AccountRead {
        AccountRead::History(HistoryQuery { limit, offset })
    }

    #[test]
    fn account_reads_send_the_key_as_a_bearer_and_the_catalog_and_status_send_none() {
        let client = PaymentsClient::new("https://aetelier.xyz/").with_token("caller-secret");
        assert!(
            format!("{:?}", client.http).contains(r#"default_headers: {"accept": "*/*"}"#),
            "the payments client holds a default header other than accept"
        );
        for (read, url) in reads() {
            let request = client.account_request(&read).unwrap().build().unwrap();
            assert_eq!(request.method(), reqwest::Method::GET, "{read:?}");
            assert_eq!(request.url().as_str(), url, "{read:?}");
            assert_eq!(
                request.headers()[AUTHORIZATION],
                "Bearer caller-secret",
                "{read:?}"
            );
            assert!(request.body().is_none(), "{read:?}");
        }
        for (path, request) in [
            (CATALOG_PATH, client.catalog_request()),
            (STATUS_PATH, client.status_request()),
        ] {
            let request = request.build().unwrap();
            assert_eq!(
                request.url().as_str(),
                format!("https://aetelier.xyz{path}")
            );
            assert!(request.headers().get(AUTHORIZATION).is_none(), "{path}");
            for value in request.headers().values() {
                let value = value.to_str().unwrap_or_default();
                assert!(!value.contains("caller-secret"), "{path}");
            }
        }
    }

    #[test]
    fn an_account_read_without_a_key_is_refused_before_any_request() {
        let client = PaymentsClient::new("https://aetelier.xyz");
        for (read, _) in reads() {
            let error = client.account_request(&read).unwrap_err();
            assert!(error.is::<MissingApiKey>(), "{read:?}");
            assert_eq!(error.to_string(), "missing API key");
        }
        let error = client
            .account_request(&AccountRead::Receipt("../limits".into()))
            .unwrap_err();
        assert!(error.to_string().starts_with("invalid memo"));
    }

    #[test]
    fn query_parameters_are_url_encoded_and_only_the_given_ones_are_sent() {
        let page = TopupsQuery {
            state: Some(" settled ".into()),
            limit: Some(5),
            before: Some("2025-01-31T23:59:59.123456+01:00".into()),
            signature: Some("5Sig".into()),
        };
        assert_eq!(
            url(AccountRead::Topups(page)),
            "https://aetelier.xyz/api/payments/topups?state=settled&limit=5&before=2025-01-31T23%3A59%3A59.123456%2B01%3A00&signature=5Sig"
        );
        let odd = TopupsQuery {
            before: Some("a&b=c d#e/f?g".into()),
            ..TopupsQuery::default()
        };
        assert_eq!(
            url(AccountRead::Topups(odd)),
            "https://aetelier.xyz/api/payments/topups?before=a%26b%3Dc+d%23e%2Ff%3Fg"
        );
        let blank = TopupsQuery {
            state: Some(" ".into()),
            limit: None,
            before: Some(String::new()),
            signature: Some("\t".into()),
        };
        assert_eq!(
            url(AccountRead::Topups(blank)),
            "https://aetelier.xyz/api/payments/topups"
        );
        assert_eq!(
            url(history(Some(10), Some(20))),
            "https://aetelier.xyz/api/payments/ledger?limit=10&offset=20"
        );
        assert_eq!(
            url(history(None, Some(0))),
            "https://aetelier.xyz/api/payments/ledger?offset=0"
        );
        assert_eq!(
            url(AccountRead::Receipt(format!(" {MEMO}\n"))),
            format!("https://aetelier.xyz/api/payments/topups/{MEMO}")
        );
        let based = PaymentsClient::new("http://svc.test/")
            .with_token("k")
            .account_request(&history(Some(1), None))
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            based.url().as_str(),
            "http://svc.test/api/payments/ledger?limit=1"
        );
    }

    #[test]
    fn a_memo_outside_the_url_safe_set_a_state_the_server_lacks_or_a_limit_out_of_range_is_refused()
    {
        let long = "a".repeat(65);
        for memo in [
            "",
            " ",
            "../limits",
            "a/b",
            "a\\b",
            "a?b",
            "a#b",
            "a%2f",
            "a b",
            "a.b",
            "~a",
            "\u{e9}",
            long.as_str(),
        ] {
            assert!(
                refused(AccountRead::Receipt(memo.into())).starts_with("invalid memo: 1 to 64"),
                "{memo:?}"
            );
        }
        assert!(is_memo(MEMO) && is_memo("a") && is_memo("A-z_09") && is_memo(&"a".repeat(64)));
        for state in ["Settled", "refunded", "settled;", "open,settled"] {
            assert_eq!(
                refused(topups(Some(state), None)),
                "invalid state: one of open, expired, settling, settled, failed",
                "{state:?}"
            );
        }
        for state in TOPUP_STATES {
            assert_eq!(
                url(topups(Some(state), None)),
                format!("https://aetelier.xyz/api/payments/topups?state={state}")
            );
        }
        for limit in [0, 101] {
            assert_eq!(
                refused(topups(None, Some(limit))),
                format!("invalid limit {limit}: 1 to 100")
            );
        }
        for limit in [1, 100] {
            assert!(url(topups(None, Some(limit))).ends_with(&format!("?limit={limit}")));
        }
        for limit in [0, 201] {
            assert_eq!(
                refused(history(Some(limit), None)),
                format!("invalid limit {limit}: 1 to 200")
            );
        }
        for limit in [1, 200] {
            assert!(url(history(Some(limit), None)).ends_with(&format!("?limit={limit}")));
        }
    }

    #[test]
    fn refusals_carry_the_http_status_and_the_servers_code() {
        let served = |status: u16, body: &str| {
            refusal(&BackendError::from_body("payments", status, body).into())
        };
        assert_eq!(
            served(404, r#"{"code":"x402_memo_not_found"}"#),
            json!({
                "ok": false,
                "error": "payments answered HTTP 404",
                "http_status": 404,
                "code": "x402_memo_not_found"
            })
        );
        assert_eq!(
            served(
                503,
                r#"{"code":"x402_disabled","error":"x402 top-up is disabled on this service"}"#
            ),
            json!({
                "ok": false,
                "error": "payments answered HTTP 503: x402 top-up is disabled on this service",
                "http_status": 503,
                "code": "x402_disabled"
            })
        );
        assert_eq!(
            served(
                403,
                r#"{"code":"TOKEN_TYPE_NOT_ALLOWED","error":"token type not allowed","docs_url":"https://aetelier.xyz/docs/help/errors/"}"#
            ),
            json!({
                "ok": false,
                "error": "payments answered HTTP 403: token type not allowed",
                "http_status": 403,
                "code": "TOKEN_TYPE_NOT_ALLOWED",
                "docs_url": "https://aetelier.xyz/docs/help/errors/"
            })
        );
        assert_eq!(
            served(401, ""),
            json!({ "ok": false, "error": "payments answered HTTP 401", "http_status": 401 })
        );
        assert_eq!(
            served(500, "ledger read: connection refused"),
            json!({
                "ok": false,
                "error": "payments answered HTTP 500: ledger read: connection refused",
                "http_status": 500
            })
        );
        let page = served(502, &format!("<html>{}</html>", "x".repeat(2000)));
        assert_eq!(page["http_status"], 502);
        assert_eq!(
            page["error"].as_str().map(str::len),
            Some("payments answered HTTP 502: ".len() + 300)
        );
        assert!(page.get("code").is_none());
        assert_eq!(
            refusal(&down().unwrap_err()),
            json!({ "ok": false, "error": "payments unreachable" })
        );
        assert_eq!(
            refusal(&MissingApiKey.into()),
            json!({ "ok": false, "error": "missing API key" })
        );
    }

    #[test]
    fn pricing_returns_the_catalog_and_the_status_as_served_or_their_refusals() {
        assert_eq!(
            pricing(Ok(catalog()), Ok(status())),
            json!({ "catalog": catalog(), "topup_status": status() })
        );
        let busy: Result<Value> = Err(BackendError::from_body(
            "payments",
            503,
            r#"{"code":"KEY_CHECK_UNAVAILABLE","error":"api key check unavailable, retry shortly"}"#,
        )
        .into());
        assert_eq!(
            pricing(down(), busy),
            json!({
                "catalog": { "ok": false, "error": "payments unreachable" },
                "topup_status": {
                    "ok": false,
                    "error": "payments answered HTTP 503: api key check unavailable, retry shortly",
                    "http_status": 503,
                    "code": "KEY_CHECK_UNAVAILABLE"
                }
            })
        );
    }

    #[test]
    fn rates_keep_the_price_fields_of_the_catalog_and_drop_the_rest() {
        let served = json!({
            "tokens_per_usd": 100,
            "action_rates": { "hawkes_fit_compute": 2, "swarm_round_compute": 1 },
            "bundles": [
                { "sku": "data_5000", "kind": "data", "units": 5000, "price_atomic": 50000000, "price_usdc": "50.0" }
            ],
            "plans": [{ "sku": "aetelier-base" }],
            "packs": [],
            "signup_grant": { "data": 100, "compute": 50, "networking": 0, "total": 150 }
        });
        assert_eq!(
            rates(Ok(served.clone())),
            json!({
                "ok": true,
                "tokens_per_usd": 100,
                "action_rates": served["action_rates"],
                "bundles": served["bundles"],
                "signup_grant": served["signup_grant"]
            })
        );
        let partial = rates(Ok(catalog()));
        assert_eq!(partial["ok"], true);
        assert_eq!(partial["action_rates"], Value::Null);
        assert_eq!(partial["bundles"], catalog()["bundles"]);
        assert!(partial.get("plans").is_none());
    }

    #[test]
    fn rates_answer_the_refusal_when_the_catalog_cannot_be_read() {
        assert_eq!(
            rates(down()),
            json!({ "ok": false, "error": "payments unreachable" })
        );
    }
}
