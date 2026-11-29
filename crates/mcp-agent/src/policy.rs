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
        if deployed.0.is_empty() && deploy_exchange != "binance" {
            println!("[adapt] deploy on {deploy_exchange} failed; falling back to binance BTCUSDT");
            deployed = try_deploy(mcp, "binance", "BTCUSDT", best_name).await;
        }
        service_id = deployed.0;
        report.deploy = deployed.1;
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
            let mut attempt = call(mcp, "fit_hawkes", json!({ "dataset_id": ds_id })).await;
            if attempt.get("fit_id").is_some() {
                report.fit_tolerance = Some(1e3);
            } else {
                let err = attempt
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("not converged");
                if err.to_lowercase().contains("payment required") || err.contains("compute tokens")
                {
                    report.fit = format!("fit blocked by billing: {err}");
                    println!("[observe] {}", report.fit);
                    break 'search;
                }
                println!("[observe] default tolerance did not converge: {err}");
                for tol in TOLERANCE_LADDER {
                    println!("[adapt] retry {ds_name} with tolerance={tol}");
                    attempt = call(
                        mcp,
                        "fit_hawkes",
                        json!({ "dataset_id": ds_id, "tolerance": tol }),
                    )
                    .await;
                    if attempt.get("fit_id").is_some() {
                        report.fit_tolerance = Some(*tol);
                        break;
                    }
                }
            }
            if attempt.get("fit_id").is_some() {
                fit = attempt;
                chosen = ds_name;
                break 'search;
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

async fn try_deploy(
    mcp: &mut McpClient,
    exchange: &str,
    symbol: &str,
    colo_best: &str,
) -> (String, String) {
    let resp = call(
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
        (
            sid.to_string(),
            format!(
                "deployed {exchange} {symbol} (service={}, binding={})",
                &sid[..8.min(sid.len())],
                &bid[..8.min(bid.len())]
            ),
        )
    } else {
        let err = resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        (
            String::new(),
            format!("deploy {exchange} {symbol} FAILED: {err}"),
        )
    }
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
