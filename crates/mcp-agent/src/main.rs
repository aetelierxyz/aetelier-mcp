mod llm;
mod mcp_client;
mod policy;

use anyhow::{Context, Result};
use serde_json::{json, Value};

use llm::Llm;
use mcp_client::McpClient;

const SYSTEM_PROMPT: &str = "You operate Aetelier — A Quant Research Infrastructure for Agents — through the \
provided tools. Do the user's steps in order. Call one tool at a time and read its result before the next \
step. Rules: to check data health call stream_scorecard (symbols may contain a slash like \
BTC/USDT — pass it as-is). To fit a model, call fit_hawkes with a dataset_id from list_datasets, \
preferring a dataset whose data_type is \"trades\". If a fit result says it did not converge, call \
fit_hawkes again on the same dataset with a larger tolerance (try 10000, then 50000). A result \
with ok false carries http_status and, when the service sends them, code, category, kind, need, \
have, topup and retry_after: branch on code and category, never on the error text. A category, an \
HTTP 402 or 429, or a retry_after is not a convergence problem: do not retry it with another \
tolerance; report its code, need, have and topup.sku instead. Always stop the collector you \
deployed by calling stop_collector at the end. Do not invent tools or arguments. Finish with a \
short plain-text summary (about five lines).";

const DEFAULT_TASK: &str = "Do these steps, then give a short summary:\n\
1. Call platform_health.\n\
2. Call query_colocation and report the top exchange by score. Call list_cex_options and confirm that exchange is deployable, noting its native symbol format.\n\
3. Call deploy_collector with exchange \"binance\", symbols [\"BTCUSDT\"], market_type \"spot\". This registers a remote (bring-your-own) collector; remember the service_id it returns and note that an agent JWT was issued (you would run the agent container yourself).\n\
4. Call collector_status for that service_id.\n\
5. Call governance_catalog, then stream_scorecard with exchange \"coinbase\", market_type \"spot\", symbol \"BTC/USDT\", datatype \"orderbook\", window_secs 3600.\n\
6. Call list_datasets, pick one whose data_type is \"trades\", and call fit_hawkes on it. If it did not converge, retry fit_hawkes on the same dataset with a larger tolerance until it converges. Report the branching_ratio and whether it beats the Poisson baseline.\n\
7. Call forecast_fit on the converged fit_id with n_forecast 10.\n\
8. Call stop_collector with the service_id from step 3.";

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let (task, server_bin) = parse_args()?;
    let llm = Llm::from_env()?;

    eprintln!("[agent] launching MCP server: {server_bin}");
    let mut mcp = McpClient::spawn(&server_bin)
        .await
        .context("spawn aetelier-mcp server")?;
    let init = mcp.initialize().await.context("MCP initialize")?;
    let server_name = init
        .get("serverInfo")
        .and_then(|s| s.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("aetelier-mcp");
    let tools = mcp.list_tools().await.context("tools/list")?;
    eprintln!(
        "[agent] connected to '{server_name}' with {} tools: {}",
        tools.len(),
        tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );

    if std::env::var("AETELIER_MCP_SKIP_HEALTH_GATE").is_err() {
        let down = health_gate(&mut mcp).await;
        if !down.is_empty() {
            eprintln!(
                "[agent] health-gate FAILED — services not ok: {}. Refusing to run \
                 (set AETELIER_MCP_SKIP_HEALTH_GATE=1 to run anyway).",
                down.join(", ")
            );
            mcp.shutdown().await;
            return Ok(());
        }
        eprintln!("[agent] health-gate: all backing services ok");
    }

    println!("\n=== TASK ===\n{task}\n");

    let report = match llm {
        Some(llm) => {
            let max_turns = std::env::var("AETELIER_MCP_MAX_TURNS")
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(14);
            eprintln!(
                "[agent] mode: LLM tool-use loop (model {}, budget ${:.2}, max_turns {max_turns})",
                llm.model(),
                llm.budget()
            );
            llm.run(SYSTEM_PROMPT, &task, &tools, &mut mcp, max_turns)
                .await?
        }
        None => {
            eprintln!(
                "[agent] mode: deterministic policy (set {} to drive with a model)",
                llm::URL_VAR
            );
            policy::run(&mut mcp, &task).await?
        }
    };

    println!("\n=== RESULT ===\n{report}");
    mcp.shutdown().await;
    Ok(())
}

async fn health_gate(mcp: &mut McpClient) -> Vec<String> {
    let text = match mcp.call_tool("platform_health", json!({})).await {
        Ok(t) => t,
        Err(e) => return vec![format!("platform_health call failed: {e}")],
    };
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    [
        "overseer",
        "api_key",
        "overdex_server",
        "overwatch",
        "overplex",
    ]
    .into_iter()
    .filter(|k| v.get(*k).and_then(Value::as_str) != Some("ok"))
    .map(|k| {
        format!(
            "{k} ({})",
            v.get(k).and_then(Value::as_str).unwrap_or("missing")
        )
    })
    .collect()
}

fn parse_args() -> Result<(String, String)> {
    let mut task = std::env::var("AETELIER_MCP_TASK").unwrap_or_else(|_| DEFAULT_TASK.to_string());
    let mut server_bin = std::env::var("AETELIER_MCP_SERVER_BIN").unwrap_or_default();

    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--task" => {
                i += 1;
                task = args.get(i).cloned().unwrap_or(task);
            }
            "--server-bin" => {
                i += 1;
                server_bin = args.get(i).cloned().unwrap_or(server_bin);
            }
            _ => {}
        }
        i += 1;
    }

    if server_bin.is_empty() {
        server_bin = default_server_bin();
    }
    Ok((task, server_bin))
}

fn default_server_bin() -> String {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("aetelier-mcp");
            if candidate.exists() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    "aetelier-mcp".to_string()
}
