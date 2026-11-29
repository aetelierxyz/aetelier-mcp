use std::time::Duration;

use anyhow::Result;
use serde_json::{json, Value};

use crate::mcp_client::McpClient;

const SUPPORTED: &[(&str, &str)] = &[
    ("binance", "BTCUSDT"),
    ("bybit", "BTCUSDT"),
    ("okx", "BTC-USDT"),
    ("kucoin", "BTC-USDT"),
    ("gateio", "BTC_USDT"),
    ("coinbase", "BTC-USD"),
    ("kraken", "BTC/USD"),
];
const DEPLOY_PREFERENCE: &[&str] = &["binance", "bybit", "okx", "kucoin", "gateio"];
const TOLERANCE_LADDER: &[f64] = &[1e4, 5e4, 1e5, 5e5];
const LONGEST_RETRY_AFTER_SECS: u64 = 30;

pub async fn run(mcp: &mut McpClient, task: &str) -> Result<String> {
    let task_lc = task.to_lowercase();
    let do_deploy = !(task_lc.contains("no deploy")
        || task_lc.contains("skip deploy")
        || task_lc.contains("don't deploy")
        || task_lc.contains("without deploy"));

    let mut report = ReportBuilder::default();
    println!("[plan] prompt-driven policy engaging (deploy={do_deploy})");

    let health = call(mcp, "platform_health", json!({})).await;
    println!("[step] platform_health -> {health}");
    report.health = summarize_health(&health);

    let colo = call(mcp, "query_colocation", json!({})).await;
    let exchanges = colo
        .get("exchanges")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let best = exchanges.first().cloned().unwrap_or(Value::Null);
    let best_name = best.get("exchange").and_then(Value::as_str).unwrap_or("?");
    let best_score = best.get("score").and_then(Value::as_f64).unwrap_or(0.0);
    println!(
        "[observe] best colocation = {best_name} (score {best_score}) over {} exchanges",
        exchanges.len()
    );
    report.colocation = format!(
        "best={best_name} score={best_score:.3}; {} exchanges ranked",
        exchanges.len()
    );

    let ranked_names: Vec<String> = exchanges
        .iter()
        .filter_map(|e| e.get("exchange").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    let (deploy_exchange, deploy_symbol) = choose_deploy(&task_lc, &ranked_names);
    println!("[decide] deploy target = {deploy_exchange} {deploy_symbol}");

    let mut service_id = String::new();
    if do_deploy {
        let mut deployed = try_deploy(mcp, &deploy_exchange, &deploy_symbol, best_name).await;
        if matches!(deployed, Deployed::Failed(_)) && deploy_exchange != "binance" {
            println!("[adapt] deploy on {deploy_exchange} failed; falling back to binance BTCUSDT");
            deployed = try_deploy(mcp, "binance", "BTCUSDT", best_name).await;
        }
        (service_id, report.deploy) = match deployed {
            Deployed::Service { id, summary } => (id, summary),
            Deployed::Blocked(summary) | Deployed::Failed(summary) => (String::new(), summary),
        };
        if !service_id.is_empty() {
            let status = call(mcp, "collector_status", json!({ "service_id": service_id })).await;
            let st = status
                .get("service")
                .and_then(|s| s.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            println!("[step] collector_status -> {st}");
            report.deploy.push_str(&format!(" status={st}"));
        }
    } else {
        report.deploy = "skipped (prompt opted out)".to_string();
    }

    let catalog = call(mcp, "governance_catalog", json!({})).await;
    let n_streams = catalog.as_array().map(|a| a.len()).unwrap_or(0);
    println!("[step] governance_catalog -> {n_streams} declared/observed streams");
    let scorecard = call(
        mcp,
        "stream_scorecard",
        json!({
            "exchange": "coinbase", "market_type": "spot",
            "symbol": "BTC/USDT", "datatype": "orderbook", "window_secs": 3600
        }),
    )
    .await;
    report.governance = summarize_scorecard(n_streams, &scorecard);
    println!("[observe] governance -> {}", report.governance);

    let datasets = call(mcp, "list_datasets", json!({})).await;
    let candidates = pick_trades_datasets(&datasets);
    if candidates.is_empty() {
        report.fit = "no suitable trades dataset available".to_string();
    } else {
        let mut fit = Value::Null;
        let mut chosen = String::new();
        'search: for d in candidates.iter().take(3) {
            let ds_id = d.get("dataset_id").and_then(Value::as_str).unwrap_or("");
            let ds_name = d
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if ds_id.is_empty() {
                continue;
            }
            println!("[decide] trying fit dataset = {ds_name} ({ds_id})");
            let tolerances =
                std::iter::once(None).chain(TOLERANCE_LADDER.iter().copied().map(Some));
            for tolerance in tolerances {
                let mut args = json!({ "dataset_id": ds_id });
                if let Some(tol) = tolerance {
                    println!("[adapt] retry {ds_name} with tolerance={tol}");
                    args["tolerance"] = json!(tol);
                }
                let attempt = call_retrying_once(mcp, "fit_hawkes", args).await;
                if attempt.get("fit_id").is_some() {
                    report.fit_tolerance = Some(tolerance.unwrap_or(1e3));
                    fit = attempt;
                    chosen = ds_name;
                    break 'search;
                }
                if let Some(reason) = blocked(&attempt) {
                    report.fit = format!("fit blocked: {reason}");
                    println!("[observe] {}", report.fit);
                    break 'search;
                }
                if tolerance.is_none() {
                    let err = attempt
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("not converged");
                    println!("[observe] default tolerance did not converge: {err}");
                }
            }
            println!(
                "[adapt] {ds_name} would not converge across the ladder; trying a smaller dataset"
            );
        }

        if let Some(fit_id) = fit
            .get("fit_id")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            report.fit = summarize_fit(&chosen, &fit);
            println!("[step] fit converged -> {}", report.fit);

            let _ = call(mcp, "get_fit", json!({ "fit_id": fit_id })).await;
            let fc = call(
                mcp,
                "forecast_fit",
                json!({ "fit_id": fit_id, "n_forecast": 10, "mc_paths": 200 }),
            )
            .await;
            report.forecast = summarize_forecast(&fc);
            println!("[step] forecast -> {}", report.forecast);
        } else if report.fit.is_empty() {
            report.fit = "no trades dataset converged across datasets/tolerances".to_string();
            println!("[observe] {}", report.fit);
        }
    }

    if do_deploy && !service_id.is_empty() {
        let stop = call(mcp, "stop_collector", json!({ "service_id": service_id })).await;
        let ok = stop.get("ok").and_then(Value::as_bool) != Some(false);
        println!(
            "[step] stop_collector -> {}",
            if ok { "stopping" } else { "error" }
        );
        report.cleanup = if ok {
            "collector stop requested".to_string()
        } else {
            format!("stop error: {stop}")
        };
    } else {
        report.cleanup = "nothing to clean up".to_string();
    }

    Ok(report.render())
}

enum Deployed {
    Service { id: String, summary: String },
    Blocked(String),
    Failed(String),
}

async fn try_deploy(
    mcp: &mut McpClient,
    exchange: &str,
    symbol: &str,
    colo_best: &str,
) -> Deployed {
    let resp = call_retrying_once(
        mcp,
        "deploy_collector",
        json!({
            "exchange": exchange,
            "symbols": [symbol],
            "market_type": "spot",
            "managed": true,
            "region": format!("colocation-best={colo_best}"),
        }),
    )
    .await;
    if let Some(sid) = resp.get("service_id").and_then(Value::as_str) {
        let bid = resp.get("binding_id").and_then(Value::as_str).unwrap_or("");
        return Deployed::Service {
            id: sid.to_string(),
            summary: format!(
                "deployed {exchange} {symbol} (service={}, binding={})",
                &sid[..8.min(sid.len())],
                &bid[..8.min(bid.len())]
            ),
        };
    }
    if let Some(reason) = blocked(&resp) {
        return Deployed::Blocked(format!("deploy {exchange} {symbol} blocked: {reason}"));
    }
    let err = resp
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    Deployed::Failed(format!("deploy {exchange} {symbol} FAILED: {err}"))
}

async fn call_retrying_once(mcp: &mut McpClient, name: &str, args: Value) -> Value {
    let reply = call(mcp, name, args.clone()).await;
    let Some(wait) = retry_wait(&reply) else {
        return reply;
    };
    println!(
        "[adapt] {name} asked for a retry after {}s; waiting, then calling it once more",
        wait.as_secs()
    );
    tokio::time::sleep(wait).await;
    call(mcp, name, args).await
}

fn retry_wait(reply: &Value) -> Option<Duration> {
    let secs = reply.get("retry_after").and_then(Value::as_u64)?;
    let refused = reply.get("ok").and_then(Value::as_bool) == Some(false);
    let waiting_cannot_clear_it = reply.get("http_status").and_then(Value::as_u64) == Some(402)
        || matches!(
            reply.get("category").and_then(Value::as_str),
            Some("units" | "access")
        );
    (refused && !waiting_cannot_clear_it && secs <= LONGEST_RETRY_AFTER_SECS)
        .then(|| Duration::from_secs(secs))
}

fn blocked(reply: &Value) -> Option<String> {
    let text = |key: &str| reply.get(key).and_then(Value::as_str);
    let count = |key: &str| reply.get(key).and_then(Value::as_u64);
    let category = text("category");
    let status = count("http_status");
    let retry_after = count("retry_after");
    let refused = reply.get("ok").and_then(Value::as_bool) == Some(false);
    let stops = matches!(category, Some("units" | "access" | "cap"))
        || matches!(status, Some(402 | 429))
        || retry_after.is_some();
    if !refused || !stops {
        return None;
    }
    let lead = text("code").or(text("error")).unwrap_or("no code");
    let mut parts = vec![lead.to_string()];
    parts.extend(category.map(|category| format!("category {category}")));
    parts.extend(status.map(|status| format!("HTTP {status}")));
    if let (Some(need), Some(have)) = (count("need"), reply.get("have").and_then(Value::as_i64)) {
        let kind = text("kind").unwrap_or("units");
        parts.push(format!("need {need} {kind}, have {have}"));
    }
    match reply.get("topup") {
        Some(Value::Null) => parts.push("no single bundle covers it".to_string()),
        Some(topup) => parts.extend(topup.get("sku").and_then(Value::as_str).map(|sku| {
            format!(
                "buy {sku} ({} units, {} USDC)",
                topup.get("units").and_then(Value::as_u64).unwrap_or(0),
                topup
                    .get("price_usdc")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
            )
        })),
        None => {}
    }
    parts.extend(retry_after.map(|secs| format!("retry after {secs}s")));
    Some(parts.join("; "))
}

fn choose_deploy(task_lc: &str, ranked: &[String]) -> (String, String) {
    for (ex, sym) in SUPPORTED {
        let explicit = task_lc.contains(&format!("on {ex}"))
            || task_lc.contains(&format!("deploy {ex}"))
            || task_lc.contains(&format!("{ex} collector"))
            || task_lc.contains(&format!("collector on {ex}"));
        if explicit {
            return (ex.to_string(), sym.to_string());
        }
    }
    for name in ranked {
        if DEPLOY_PREFERENCE.contains(&name.as_str()) {
            if let Some((ex, sym)) = SUPPORTED.iter().find(|(e, _)| e == name) {
                return (ex.to_string(), sym.to_string());
            }
        }
    }
    ("binance".to_string(), "BTCUSDT".to_string())
}

fn pick_trades_datasets(datasets: &Value) -> Vec<Value> {
    let mut trades: Vec<Value> = datasets
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|d| d.get("data_type").and_then(Value::as_str) == Some("trades"))
                .filter(|d| {
                    let b = d.get("size_bytes").and_then(Value::as_u64).unwrap_or(0);
                    (250_000..=1_500_000).contains(&b)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    trades.sort_by_key(|d| {
        d.get("size_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX)
    });
    trades
}

fn summarize_health(h: &Value) -> String {
    let g = |k: &str| h.get(k).and_then(Value::as_str).unwrap_or("?");
    format!(
        "overseer={} api_key={} overdex={} overwatch={} overplex={}",
        g("overseer"),
        g("api_key"),
        g("overdex_server"),
        g("overwatch"),
        g("overplex")
    )
}

fn summarize_scorecard(n_streams: usize, sc: &Value) -> String {
    let comp = sc.get("completeness");
    let status = comp
        .and_then(|c| c.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("n/a");
    let pct = comp
        .and_then(|c| c.get("completeness_pct"))
        .and_then(Value::as_f64)
        .unwrap_or(-1.0);
    let q = sc.get("quality");
    let sev = q
        .and_then(|q| q.get("max_severity"))
        .and_then(Value::as_str)
        .unwrap_or("none");
    let exc = q
        .and_then(|q| q.get("exception_count"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    format!(
        "{n_streams} streams; coinbase BTC/USDT orderbook completeness={status} ({:.1}%), quality max_severity={sev} ({exc} exceptions)",
        if pct < 0.0 { 0.0 } else { pct * 100.0 }
    )
}

fn summarize_fit(ds_name: &str, fit: &Value) -> String {
    let p = fit.get("parameters");
    let d = fit.get("diagnostics");
    let mu = p
        .and_then(|p| p.get("mu"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let alpha = p
        .and_then(|p| p.get("alpha"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let beta = p
        .and_then(|p| p.get("beta"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let br = d
        .and_then(|d| d.get("branching_ratio"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let conv = d
        .and_then(|d| d.get("converged"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let lr = fit
        .get("baseline")
        .and_then(|b| b.get("lr_reject_h0"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let n = fit
        .get("data")
        .and_then(|d| d.get("n_events_train"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let verdict = if lr {
        "self-exciting (rejects Poisson)"
    } else {
        "indistinguishable from Poisson"
    };
    format!(
        "{ds_name}: converged={conv}, mu={mu:.3e} alpha={alpha:.3e} beta={beta:.3e}, branching_ratio={br:.3}, n_train={n} -> {verdict}"
    )
}

fn summarize_forecast(fc: &Value) -> String {
    let pts = fc.get("points").and_then(Value::as_array);
    match pts.and_then(|p| p.last()) {
        Some(last) => {
            let n = fc.get("n_forecast").and_then(Value::as_u64).unwrap_or(0);
            let horizon = last.get("ts_ms").and_then(Value::as_f64).unwrap_or(0.0);
            let gap = last.get("gap_ms").and_then(Value::as_f64).unwrap_or(0.0);
            format!(
                "{n}-step forecast; final cumulative gap ~{:.0}ms (horizon ts {:.0}ms)",
                gap, horizon
            )
        }
        None => format!(
            "no forecast ({})",
            fc.get("error")
                .and_then(Value::as_str)
                .unwrap_or("unavailable")
        ),
    }
}

async fn call(mcp: &mut McpClient, name: &str, args: Value) -> Value {
    match mcp.call_tool(name, args).await {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text })),
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    }
}

#[derive(Default)]
struct ReportBuilder {
    health: String,
    colocation: String,
    deploy: String,
    governance: String,
    fit: String,
    fit_tolerance: Option<f64>,
    forecast: String,
    cleanup: String,
}

impl ReportBuilder {
    fn render(&self) -> String {
        let tol = self
            .fit_tolerance
            .map(|t| format!("{t:.0}"))
            .unwrap_or_else(|| "n/a".to_string());
        format!(
            "AETELIER MCP — ENGAGEMENT REPORT\n\
             ================================\n\
             health      : {}\n\
             colocation  : {}\n\
             deploy      : {}\n\
             governance  : {}\n\
             fit         : {}  [tolerance used: {}]\n\
             forecast    : {}\n\
             cleanup     : {}\n",
            self.health,
            self.colocation,
            self.deploy,
            self.governance,
            self.fit,
            tol,
            self.forecast,
            self.cleanup,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_units_refusal_names_the_shortfall_and_the_bundle_that_clears_it() {
        let reply = json!({
            "ok": false,
            "error": "overdex 402: this fit costs 2 compute tokens; your balance is 0",
            "http_status": 402,
            "code": "INSUFFICIENT_COMPUTE_TOKENS",
            "category": "units",
            "kind": "compute",
            "need": 2,
            "have": 0,
            "topup": {
                "sku": "compute_100",
                "units": 100,
                "price_usdc": "1.0",
                "catalog_url": "https://aetelier.xyz/api/payments/catalog"
            },
            "docs_url": "https://aetelier.xyz/docs/help/errors/#insufficient-compute-tokens"
        });
        assert_eq!(
            blocked(&reply).as_deref(),
            Some("INSUFFICIENT_COMPUTE_TOKENS; category units; HTTP 402; need 2 compute, have 0; buy compute_100 (100 units, 1.0 USDC)")
        );
        let mut uncovered = reply.clone();
        uncovered["topup"] = Value::Null;
        assert!(blocked(&uncovered)
            .unwrap()
            .ends_with("need 2 compute, have 0; no single bundle covers it"));
        let mut with_wait = reply.clone();
        with_wait["retry_after"] = json!(5);
        assert_eq!(retry_wait(&with_wait), None);
    }

    #[test]
    fn a_short_retry_after_is_waited_out_once_and_only_a_second_refusal_stops_the_step() {
        let busy = json!({ "ok": false, "error": "e", "http_status": 503, "code": "KEY_CHECK_UNAVAILABLE", "retry_after": 5 });
        assert_eq!(retry_wait(&busy), Some(Duration::from_secs(5)));
        assert_eq!(
            blocked(&busy).as_deref(),
            Some("KEY_CHECK_UNAVAILABLE; HTTP 503; retry after 5s")
        );
        let cap = json!({ "ok": false, "error": "e", "http_status": 429, "code": "FIT_MAX_PER_TENANT", "category": "cap", "retry_after": 30 });
        assert_eq!(retry_wait(&cap), Some(Duration::from_secs(30)));
        assert_eq!(
            blocked(&cap).as_deref(),
            Some("FIT_MAX_PER_TENANT; category cap; HTTP 429; retry after 30s")
        );
        assert_eq!(
            retry_wait(&json!({ "ok": false, "http_status": 503 })),
            None
        );
        assert_eq!(
            retry_wait(&json!({ "fit_id": "f1", "retry_after": 5 })),
            None
        );
    }

    #[test]
    fn access_refusals_and_long_waits_stop_the_step_at_once() {
        let access = json!({ "ok": false, "error": "e", "http_status": 402, "code": "TIER_TOO_LOW", "category": "access", "retry_after": 5 });
        assert_eq!(retry_wait(&access), None);
        assert_eq!(
            blocked(&access).as_deref(),
            Some("TIER_TOO_LOW; category access; HTTP 402; retry after 5s")
        );
        let paid = json!({ "ok": false, "error": "e", "http_status": 402, "code": "CONCURRENT_CAP_REACHED", "category": "cap", "retry_after": 5 });
        assert_eq!(retry_wait(&paid), None);
        let later = json!({ "ok": false, "error": "e", "http_status": 429, "code": "RATE_LIMITED", "retry_after": 31 });
        assert_eq!(retry_wait(&later), None);
        assert_eq!(
            blocked(&later).as_deref(),
            Some("RATE_LIMITED; HTTP 429; retry after 31s")
        );
        let uncoded = json!({ "ok": false, "error": "overdex 402: payment required: this fit costs 2 compute tokens; your balance is 0", "http_status": 402 });
        assert_eq!(
            blocked(&uncoded).as_deref(),
            Some("overdex 402: payment required: this fit costs 2 compute tokens; your balance is 0; HTTP 402")
        );
        assert_eq!(
            blocked(&json!({ "ok": false, "http_status": 429 })).as_deref(),
            Some("no code; HTTP 429")
        );
    }

    #[test]
    fn a_non_converged_fit_or_the_error_text_alone_leaves_the_ladder_running() {
        let not_converged = json!({
            "ok": false,
            "error": "overdex 400: validation error: estimation did not produce a usable result: Not converged after 50000 iterations (gradient norm = 3e4)",
            "http_status": 400
        });
        assert_eq!(blocked(&not_converged), None);
        assert_eq!(retry_wait(&not_converged), None);
        assert_eq!(
            blocked(&json!({ "ok": false, "error": "payment required: compute tokens" })),
            None
        );
        assert_eq!(
            blocked(&json!({ "fit_id": "f1", "category": "units", "http_status": 402 })),
            None
        );
    }
}
