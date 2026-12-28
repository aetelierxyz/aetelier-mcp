use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::Request;
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use rmcp::{
    handler::server::router::tool::ToolRouter,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    schemars,
    service::RequestContext,
    tool, tool_handler, tool_router,
    transport::{
        stdio,
        streamable_http_server::{
            session::never::NeverSessionManager, StreamableHttpServerConfig, StreamableHttpService,
        },
    },
    ErrorData as McpError, RoleServer, ServerHandler, ServiceExt,
};
use serde::Deserialize;
use serde_json::{json, Value};

use aetelier_mcp_core::payments::{self, AccountRead, HistoryQuery, TopupsQuery};
use aetelier_mcp_core::signals::{add_stream_connection, add_stream_connections};
use aetelier_mcp_core::{
    colocation, BackendError, CatalogFilter, Config, CreateEndpoint, DataAgentSpec, Datatypes,
    FitParams, ForecastParams, InstrumentFilter, MissingApiKey, Platform, ReplayWindow, SignalMode,
    SyncSpec,
};
use aetelier_types::config::markets::market_config::{GridFrequency, SyncMode};

const DEFAULT_LISTEN: &str = "127.0.0.1:8330";
const DEFAULT_ALLOWED_HOSTS: &str = "localhost,127.0.0.1,::1";
const USAGE: &str = "usage: aetelier-mcp [serve [--listen <addr>]]";
const API_KEY_MISSING: &str = "API_KEY_MISSING";
const HTTP_MISSING_KEY: &str = "missing API key: send Authorization: Bearer <API key>";
const STDIO_MISSING_KEY: &str =
    "missing API key: set AETELIER_API_KEY to an API key from the webapp (Settings → Security)";

#[derive(Clone)]
struct AetelierMcp {
    platform: Platform,
    hosted: bool,
    tool_router: ToolRouter<AetelierMcp>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct DeployCollectorArgs {
    #[schemars(
        description = "Exchange id, lowercase (e.g. \"binance\", \"coinbase\", \"kraken\")."
    )]
    exchange: String,
    #[schemars(
        description = "Exactly one symbol: each collector runs a single symbol; deploy one collector per symbol. Pass BASE/QUOTE (e.g. \"USDT/BRL\") or the exchange spelling (e.g. binance \"USDTBRL\", okx \"USDT-BRL\"). Find listed pairs with search_instruments."
    )]
    symbols: Vec<String>,
    #[serde(default)]
    #[schemars(description = "\"spot\" (default), \"perpetual\", etc.")]
    market_type: Option<String>,
    #[serde(default)]
    #[schemars(description = "Advisory: the colocation region this choice is based on.")]
    region: Option<String>,
    #[serde(default)]
    #[schemars(description = "Collect an order book (default true).")]
    orderbook: Option<bool>,
    #[serde(default)]
    #[schemars(description = "Order book depth (default 50).")]
    orderbook_depth: Option<u32>,
    #[serde(default)]
    #[schemars(description = "Collect trades (default true).")]
    trades: Option<bool>,
    #[serde(default)]
    #[schemars(description = "Collect liquidations (default false).")]
    liquidations: Option<bool>,
    #[serde(default)]
    #[schemars(description = "Collect funding rates (default false).")]
    funding_rates: Option<bool>,
    #[serde(default)]
    #[schemars(description = "Collect open interest (default false).")]
    open_interest: Option<bool>,
    #[serde(default)]
    #[schemars(
        description = "\"market\" (default): a synchronized MarketWorker that reads [collect.sync]. \"data\": a raw DataWorker with no sync grid."
    )]
    kind: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "true: the platform spawns and owns the agent (paid tier; the free tier is refused with TIER_TOO_LOW). false (default): bring-your-own; returns the agent JWT to run your own agent container."
    )]
    managed: Option<bool>,
    #[serde(default)]
    #[schemars(
        description = "kind \"market\" only. Which event drives the sync grid clock: \"on_trade\" (default), \"on_orderbook\", \"on_liquidation\" (needs liquidations true) or \"on_time\". \"on_slot\" is Solana-only and refused here."
    )]
    sync_mode: Option<SyncMode>,
    #[serde(default)]
    #[schemars(
        description = "kind \"market\" only. Sync grid spacing: value at least 1 and unit \"Nanos\", \"Micros\", \"Millis\" or \"Secs\" (default 100 Millis)."
    )]
    update_frequency: Option<GridFrequency>,
    #[serde(default)]
    #[schemars(
        description = "kind \"market\" only. Grid ticks buffered before each Parquet flush, 1 to 2000 (default 300)."
    )]
    flush_threshold: Option<u32>,
}

const DEFAULT_COLLECTOR_KIND: &str = "market";
const INVALID_ARGUMENT: &str = "INVALID_ARGUMENT";
const ONE_SYMBOL_PER_COLLECTOR: &str =
    "invalid symbols: each collector runs a single symbol; pass exactly one and deploy one collector per symbol";
const SLOT_SYNC_REFUSED: &str =
    "invalid sync_mode: \"on_slot\" is Solana-only and cannot be deployed through deploy_collector";
const SYNC_ARGS_NEED_MARKET: &str =
    "invalid arguments: sync_mode, update_frequency and flush_threshold apply to kind \"market\" only";
const FLUSH_THRESHOLD_RANGE: &str = "invalid flush_threshold: 1 to 2000";
const LIQUIDATION_SYNC_NEEDS_LIQUIDATIONS: &str =
    "invalid sync_mode: \"on_liquidation\" needs liquidations true";
const FLUSH_THRESHOLD_MAX: u32 = 2000;

fn deploy_plan(a: DeployCollectorArgs) -> Result<(DataAgentSpec, String), Value> {
    if a.symbols.len() != 1 {
        return Err(invalid_argument(ONE_SYMBOL_PER_COLLECTOR));
    }
    let kind = a.kind.unwrap_or_else(|| DEFAULT_COLLECTOR_KIND.into());
    let datatypes = Datatypes {
        orderbook: a.orderbook.unwrap_or(true),
        orderbook_depth: a.orderbook_depth.or(Some(50)),
        trades: a.trades.unwrap_or(true),
        liquidations: a.liquidations.unwrap_or(false),
        funding_rates: a.funding_rates.unwrap_or(false),
        open_interest: a.open_interest.unwrap_or(false),
    };
    let sync_args_given =
        a.sync_mode.is_some() || a.update_frequency.is_some() || a.flush_threshold.is_some();
    let sync = if kind == DEFAULT_COLLECTOR_KIND {
        let defaults = SyncSpec::default();
        let sync = SyncSpec {
            sync_mode: a.sync_mode.unwrap_or(defaults.sync_mode),
            update_frequency: a.update_frequency.unwrap_or(defaults.update_frequency),
            flush_threshold: a.flush_threshold.unwrap_or(defaults.flush_threshold),
        };
        if sync.sync_mode == SyncMode::OnSlot {
            return Err(invalid_argument(SLOT_SYNC_REFUSED));
        }
        if !(1..=FLUSH_THRESHOLD_MAX).contains(&sync.flush_threshold) {
            return Err(invalid_argument(FLUSH_THRESHOLD_RANGE));
        }
        if sync.sync_mode == SyncMode::OnLiquidation && !datatypes.liquidations {
            return Err(invalid_argument(LIQUIDATION_SYNC_NEEDS_LIQUIDATIONS));
        }
        Some(sync)
    } else {
        if sync_args_given {
            return Err(invalid_argument(SYNC_ARGS_NEED_MARKET));
        }
        None
    };
    let spec = DataAgentSpec {
        exchange: a.exchange,
        symbols: a.symbols,
        market_type: a.market_type.unwrap_or_else(|| "spot".into()),
        datatypes,
        output_dir: None,
        managed: a.managed.unwrap_or(false),
        region: a.region,
        sync,
    };
    Ok((spec, kind))
}

fn invalid_argument(error: &str) -> Value {
    json!({ "ok": false, "error": error, "code": INVALID_ARGUMENT })
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ServiceIdArg {
    service_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct CommandArgs {
    service_id: String,
    #[schemars(description = "One of: task_pause, task_resume, binding_release, agent_restart.")]
    kind: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ColocationArgs {
    #[serde(default)]
    #[schemars(
        description = "Optional exchange filter; omit for all exchanges (ranked by score)."
    )]
    exchange: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct InstrumentArgs {
    #[serde(default)]
    #[schemars(
        description = "Text to match: a currency (\"brl\"), a pair (\"usdt/brl\") or the exchange spelling (\"usdtbrl\", \"usdt-brl\"). Case does not matter. Omit to list the venue's pairs."
    )]
    q: Option<String>,
    #[serde(default)]
    #[schemars(description = "Exchange id, lowercase; omit for all exchanges.")]
    venue: Option<String>,
    #[serde(default)]
    #[schemars(description = "\"spot\" or \"perpetual\"; omit for both.")]
    market_type: Option<String>,
    #[serde(default)]
    #[schemars(description = "Most rows to return, 1 to 500 (default 50).")]
    limit: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct CatalogArgs {
    #[serde(default)]
    exchange: Option<String>,
    #[serde(default)]
    market_type: Option<String>,
    #[serde(default)]
    symbol: Option<String>,
    #[serde(default)]
    datatype: Option<String>,
    #[serde(default)]
    #[schemars(description = "Filter by presence: present | absent | stale.")]
    presence: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ScorecardArgs {
    exchange: String,
    market_type: String,
    #[schemars(
        description = "Symbol as the platform records it — may contain a slash (e.g. \"BTC/USDT\")."
    )]
    symbol: String,
    #[schemars(description = "orderbook | trades | funding | open_interest | liquidations.")]
    datatype: String,
    #[serde(default)]
    #[schemars(description = "Recompute completeness live over this trailing window (seconds).")]
    window_secs: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct FitArgs {
    #[schemars(
        description = "dataset_id from `list_datasets` (prefer a *trades* dataset for Hawkes)."
    )]
    dataset_id: String,
    #[serde(default)]
    #[schemars(
        description = "Convergence tolerance on the gradient infinity-norm. The server default\n(1e3) is tight for real data; loosen (e.g. 1e4, 5e4) if a fit reports\n\"Not converged\"."
    )]
    tolerance: Option<f64>,
    #[serde(default)]
    #[schemars(description = "Optimizer iteration cap (server default 50000).")]
    max_iter: Option<usize>,
    #[serde(default)]
    #[schemars(description = "Train split fraction (server default 0.8).")]
    train_ratio: Option<f64>,
    #[serde(default)]
    #[schemars(description = "Gradient-ascent step (server default 1e-2).")]
    learning_rate: Option<f64>,
    #[serde(default)]
    seed: Option<u64>,
    #[serde(default)]
    #[schemars(
        description = "Aggregate fills into taker orders before fitting. Omit to accept\nthe server default (on for trades); set false to fit the raw fills.\nA venue reports one row per resting order consumed, so several fills\nshare a timestamp; aggregating fits the taker order, not the fill."
    )]
    aggregate: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct FitIdArg {
    fit_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ForecastArgs {
    fit_id: String,
    #[serde(default)]
    #[schemars(description = "Steps to forecast (server default 50).")]
    n_forecast: Option<usize>,
    #[serde(default)]
    #[schemars(description = "Monte-Carlo paths; >1 gives a p25/p75 band (server default 500).")]
    mc_paths: Option<usize>,
    #[serde(default)]
    seed: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ClarionRequestArgs {
    #[schemars(description = "Id of one of your completed traces, such as tr_0123456789ab")]
    trace_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ClarionStatusArgs {
    #[serde(default)]
    #[schemars(description = "Request id from clarion_request; omit to list every request")]
    request_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ClarionRecordArgs {
    #[schemars(description = "record_id of a bound request, from clarion_status")]
    record_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ClarionDownloadArgs {
    #[schemars(description = "record_id of a bound request, from clarion_status")]
    record_id: String,
    #[serde(default)]
    #[schemars(
        description = "Directory that receives <record_id>/; defaults to AETELIER_CLARION_DIR or clarion-records; ignored over HTTP, where nothing is written"
    )]
    dir: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct BuyUnitsArgs {
    #[schemars(
        description = "Bundle sku from the payments catalog, such as data_5000 or compute_25000"
    )]
    sku: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ReceiptArgs {
    #[schemars(
        description = "Memo of one of your top-ups, from the memo: line of aetelier-ledger-cli buy or from topups; 1 to 64 characters of [A-Za-z0-9_-]"
    )]
    memo: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TopupsArgs {
    #[serde(default)]
    #[schemars(
        description = "Only top-ups in this state: open, expired, settling, settled or failed"
    )]
    state: Option<String>,
    #[serde(default)]
    #[schemars(description = "Top-ups per page, 1 to 100; the server default is 20")]
    limit: Option<u32>,
    #[serde(default)]
    #[schemars(
        description = "Only top-ups created before this RFC 3339 time; pass next_before from the previous page"
    )]
    before: Option<String>,
    #[serde(default)]
    #[schemars(description = "Only the top-up paid by this base58 Solana transaction signature")]
    signature: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct HistoryArgs {
    #[serde(default)]
    #[schemars(description = "Entries per page, 1 to 200; the server default is 50")]
    limit: Option<u32>,
    #[serde(default)]
    #[schemars(description = "Entries to skip, newest first; the server default is 0")]
    offset: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum SignalModeArg {
    Replay,
    Live,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SignalsCreateArgs {
    #[schemars(
        description = "replay: score a past window of recorded trades; live: score upcoming trades from your running collectors"
    )]
    mode: SignalModeArg,
    #[schemars(
        description = "swarm_id of a converged run you own; its consensus kernel and per-venue baselines are the trained model"
    )]
    source_swarm_id: String,
    #[serde(default)]
    #[schemars(description = "replay only: window start, UTC epoch microseconds")]
    t0_us: Option<u64>,
    #[serde(default)]
    #[schemars(description = "replay only: window end, exclusive, UTC epoch microseconds")]
    t1_us: Option<u64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct EndpointIdArg {
    #[schemars(description = "endpoint_id from signals_create or signals_list")]
    endpoint_id: String,
}

fn create_endpoint_body(a: SignalsCreateArgs) -> CreateEndpoint {
    CreateEndpoint {
        source_swarm_id: a.source_swarm_id,
        mode: match a.mode {
            SignalModeArg::Replay => SignalMode::Replay,
            SignalModeArg::Live => SignalMode::Live,
        },
        replay: match (a.t0_us, a.t1_us) {
            (Some(t0_us), Some(t1_us)) => Some(ReplayWindow { t0_us, t1_us }),
            _ => None,
        },
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SwarmQuoteArgs {
    #[schemars(description = "Learners in the run, the members of the spec")]
    members: u64,
    #[schemars(description = "Round cap of the run, the rounds_max of the spec")]
    rounds_max: u64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct CreateSwarmArgs {
    #[schemars(
        description = "SwarmSpec JSON object, sent as given. Required: mode (central or mesh), algorithm (consensus-cta, consensus-atc, gradient-tracking, push-sum, gradient-push, gradient-tracking-directed, apull-bpush or apull-bpush-receiver), dim, members (2 or more), step ({\"kind\":\"constant\",\"alpha\":0.05} or {\"kind\":\"diminishing\",\"a\":1.0,\"b\":0.75}), rounds_max, round_timeout_ms, disagreement_tol and objective ({\"kind\":\"synthetic_quadratic\",\"spread\":1.0}, {\"kind\":\"ridge\",\"seed\":42,\"samples_per_agent\":40,\"lambda\":0.1} or a profiled_hawkes objective over your recorded trades). Optional: topology ({\"kind\":\"complete\"} by default, {\"kind\":\"ring\",\"directed\":true}, edges, geo_k_nearest or geo_live)."
    )]
    spec: serde_json::Map<String, Value>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SwarmIdArg {
    #[schemars(description = "swarm_id from create_swarm or list_swarms")]
    swarm_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SwarmRoundsArgs {
    #[schemars(description = "swarm_id from create_swarm or list_swarms")]
    swarm_id: String,
    #[serde(default)]
    #[schemars(description = "Rounds to return, 1 to 1000; the server default is 1000")]
    limit: Option<u32>,
}

#[tool_router]
impl AetelierMcp {
    fn new(platform: Platform, hosted: bool) -> Self {
        Self {
            platform,
            hosted,
            tool_router: Self::tool_router(),
        }
    }

    fn platform_for(&self, ctx: &RequestContext<RoleServer>) -> Platform {
        match ctx
            .extensions
            .get::<axum::http::request::Parts>()
            .and_then(|parts| bearer_token(&parts.headers))
        {
            Some(key) => self.platform.with_api_key(key),
            None => self.platform.clone(),
        }
    }

    #[tool(
        description = "Reachability from this server: overseer liveness, your API key, and one read each from overdex-server, overwatch and overplex. Each value is ok, an HTTP status, an error, or skipped when no API key is set. Call first."
    )]
    async fn platform_health(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        ok_json(&self.platform_for(&ctx).health().await)
    }

    #[tool(description = "List the caller's deployed market-data collectors (services + status).")]
    async fn list_collectors(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(self.platform_for(&ctx).overseer.list_services().await)
    }

    #[tool(
        description = "Deploy a market-data collector for one listed pair on an exchange, given as BASE/QUOTE or in the exchange spelling. A pair the exchange does not list is refused; one that is listed but not trading deploys and returns warnings. With managed false (default) it registers a bring-your-own collector and returns service_id, binding_id and the agent JWT for running your own agent container against the gateway; with managed true the platform spawns and owns the agent (paid tier)."
    )]
    async fn deploy_collector(
        &self,
        Parameters(a): Parameters<DeployCollectorArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let (spec, kind) = match deploy_plan(a) {
            Ok(plan) => plan,
            Err(refused) => return ok_json(&refused),
        };
        respond(self.platform_for(&ctx).overseer.deploy(&spec, &kind).await)
    }

    #[tool(
        description = "Get a collector's status (service + binding + recent commands) by service_id."
    )]
    async fn collector_status(
        &self,
        Parameters(a): Parameters<ServiceIdArg>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(
            self.platform_for(&ctx)
                .overseer
                .get_service(&a.service_id)
                .await,
        )
    }

    #[tool(
        description = "Send a live command to a collector: task_pause, task_resume, binding_release, agent_restart."
    )]
    async fn collector_command(
        &self,
        Parameters(a): Parameters<CommandArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(
            self.platform_for(&ctx)
                .overseer
                .service_command(&a.service_id, &a.kind)
                .await,
        )
    }

    #[tool(
        description = "Stop (operator-stop) a collector by service_id. Use this to clean up a collector you deployed."
    )]
    async fn stop_collector(
        &self,
        Parameters(a): Parameters<ServiceIdArg>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(
            self.platform_for(&ctx)
                .overseer
                .stop_service(&a.service_id)
                .await,
        )
    }

    #[tool(
        description = "Health of a deployed collector by service_id: a top-line verdict (healthy | starting | degraded | silent) plus liveness (connected, heartbeat_age_s, ws_latency_ms) and data landing (rows_last_5m, last_row_age_s, expected_first_data_by). Answers 'is the collector I deployed actually producing data?' — a fresh deploy reads as 'starting' until data lands."
    )]
    async fn collector_health(
        &self,
        Parameters(a): Parameters<ServiceIdArg>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(
            self.platform_for(&ctx)
                .collector_health(&a.service_id)
                .await,
        )
    }

    #[tool(
        description = "Query the colocation oracle for the best AWS region per exchange, ranked by latency score. Omit exchange for all."
    )]
    async fn query_colocation(
        &self,
        Parameters(a): Parameters<ColocationArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let platform = self.platform_for(&ctx);
        respond(colocation::query_colocation(&platform.overplex, a.exchange.as_deref()).await)
    }

    #[tool(
        description = "List every deployable CEX option: the supported venues with their native symbol format (with example), market types, valid orderbook depths and datatype availability. Consult this before deploy_collector, and search_instruments for the pairs each venue lists."
    )]
    async fn list_cex_options(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(self.platform_for(&ctx).overwatch.collector_options().await)
    }

    #[tool(
        description = "Search the pairs the supported exchanges list, refreshed daily: pair (BASE/QUOTE), exchange symbol, market type, status and whether it is trading. Pass a returned pair or symbol to deploy_collector.",
        annotations(read_only_hint = true)
    )]
    async fn search_instruments(
        &self,
        Parameters(a): Parameters<InstrumentArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let f = InstrumentFilter {
            venue: a.venue,
            market_type: a.market_type,
            q: a.q,
            limit: a.limit,
        };
        respond(self.platform_for(&ctx).overseer.instruments(&f).await)
    }

    #[tool(
        description = "Governance catalog of your collectors: every declared stream reconciled with observed reality (presence present|absent|stale). Optional filters."
    )]
    async fn governance_catalog(
        &self,
        Parameters(a): Parameters<CatalogArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let f = CatalogFilter {
            exchange: a.exchange,
            market_type: a.market_type,
            symbol: a.symbol,
            datatype: a.datatype,
            presence: a.presence,
        };
        respond(
            self.platform_for(&ctx)
                .overseer
                .governance_catalog(&f)
                .await,
        )
    }

    #[tool(
        description = "Completeness + quality scorecard for one of your streams. window_secs recomputes completeness live over a trailing window, bounded by your plan. Symbols may contain a slash."
    )]
    async fn stream_scorecard(
        &self,
        Parameters(a): Parameters<ScorecardArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(
            self.platform_for(&ctx)
                .overseer
                .stream_scorecard(
                    &a.exchange,
                    &a.market_type,
                    &a.symbol,
                    &a.datatype,
                    a.window_secs,
                )
                .await,
        )
    }

    #[tool(
        description = "Your recorded parquet datasets in the lake: one entry per binding, venue, market type, symbol and datatype, with file count, size and last write time."
    )]
    async fn governance_datasets(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(self.platform_for(&ctx).overseer.governance_datasets().await)
    }

    #[tool(
        description = "List fittable datasets (venue/symbol/datatype) with an opaque dataset_id each."
    )]
    async fn list_datasets(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(self.platform_for(&ctx).overdex.datasets().await)
    }

    #[tool(description = "The fit price in compute tokens.")]
    async fn fit_pricing(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(self.platform_for(&ctx).overdex.pricing().await)
    }

    #[tool(
        description = "Fit a univariate Hawkes process (MLE) to a dataset and persist it. Returns fitted params + diagnostics (the chart series are omitted; fetch with get_fit). A non-converged fit returns an error you can adapt to by loosening tolerance."
    )]
    async fn fit_hawkes(
        &self,
        Parameters(a): Parameters<FitArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let params = FitParams {
            dataset_id: a.dataset_id,
            tolerance: a.tolerance,
            max_iter: a.max_iter,
            train_ratio: a.train_ratio,
            learning_rate: a.learning_rate,
            seed: a.seed,
            gap_threshold_secs: None,
            aggregate: a.aggregate,
        };
        let r = self
            .platform_for(&ctx)
            .overdex
            .create_fit(&params)
            .await
            .map(|mut v| {
                if let Some(o) = v.as_object_mut() {
                    o.remove("series");
                }
                v
            });
        respond(r)
    }

    #[tool(description = "List the caller's fit runs, newest first.")]
    async fn list_fits(&self, ctx: RequestContext<RoleServer>) -> Result<CallToolResult, McpError> {
        respond(self.platform_for(&ctx).overdex.list_fits().await)
    }

    #[tool(
        description = "Fetch a persisted fit artifact (full, including chart series) by fit_id."
    )]
    async fn get_fit(
        &self,
        Parameters(a): Parameters<FitIdArg>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(self.platform_for(&ctx).overdex.get_fit(&a.fit_id).await)
    }

    #[tool(
        description = "Forecast event arrivals from a stored fit (median + p25/p75 band). Reproducible for a given seed."
    )]
    async fn forecast_fit(
        &self,
        Parameters(a): Parameters<ForecastArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let params = ForecastParams {
            n_forecast: a.n_forecast,
            mc_paths: a.mc_paths,
            seed: a.seed,
        };
        respond(
            self.platform_for(&ctx)
                .overdex
                .forecast(&a.fit_id, &params)
                .await,
        )
    }

    #[tool(
        description = "Request a Clarion attestation (trace-completed.v1) of one of your completed traces. Returns the request; poll clarion_status until it is bound or failed. Asking again for the same trace returns the open or bound request."
    )]
    async fn clarion_request(
        &self,
        Parameters(a): Parameters<ClarionRequestArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(self.platform_for(&ctx).clarion.request(&a.trace_id).await)
    }

    #[tool(
        description = "Status of a Clarion request by request_id, or every request when it is omitted. Status moves requested, built, committed, revealed, bound; a bound request carries its record_id and on-chain window."
    )]
    async fn clarion_status(
        &self,
        Parameters(a): Parameters<ClarionStatusArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let platform = self.platform_for(&ctx);
        match a.request_id {
            Some(id) => respond(platform.clarion.status(&id).await),
            None => respond(platform.clarion.requests().await),
        }
    }

    #[tool(
        description = "Server verification report of a bound Clarion record: layer 1 formulae, layer 2 chain, layer 3 artifacts, partial when files are withheld. A convenience; verify independently with clarion_download."
    )]
    async fn clarion_report(
        &self,
        Parameters(a): Parameters<ClarionRecordArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(self.platform_for(&ctx).clarion.report(&a.record_id).await)
    }

    #[tool(
        description = "Download a bound Clarion record into <dir>/<record_id>: attestation, released artifacts, withheld declaration and window snapshot, each checked against its sha256. Returns the paths, the withheld file names and the shell commands that clone and build aetelier-clarion v0.1.0 next to the record, read its window from a public RPC and verify it. Over HTTP nothing is written: it returns each file's URL and sha256, fetch commands that read AETELIER_API_KEY and check every file, and the same verify commands."
    )]
    async fn clarion_download(
        &self,
        Parameters(a): Parameters<ClarionDownloadArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let platform = self.platform_for(&ctx);
        if self.hosted {
            let public_url = platform.config.public_url.clone();
            return respond(
                platform
                    .clarion
                    .download_plan(&a.record_id, &public_url)
                    .await,
            );
        }
        let dir = PathBuf::from(a.dir.unwrap_or_else(|| platform.config.clarion_dir.clone()));
        respond(platform.clarion.download(&a.record_id, &dir).await)
    }

    #[tool(
        description = "Does not buy units, over stdio or HTTP: this server never signs or pays. Buying through MCP only happens locally, with aetelier-ledger-cli on the agent's own machine, where its wallet key lives. A security decision by the Aetelier team: Aetelier hosts no wallet keys. Returns the sku's bundle, the x402 payment terms and top-up status as served, and the CLI steps that buy it there. An unknown or invalid sku returns ok false with valid_skus and the same note.",
        annotations(read_only_hint = true)
    )]
    async fn buy_units(
        &self,
        Parameters(a): Parameters<BuyUnitsArgs>,
    ) -> Result<CallToolResult, McpError> {
        ok_json(&self.platform.payments.buy_guidance(&a.sku).await)
    }

    #[tool(
        description = "Your unit balances and whether this account may buy units: tokens (data, compute, networking), plan, plan_status, tier and topup_allowed, from GET /api/payments/entitlements with your API key, as served.",
        annotations(read_only_hint = true)
    )]
    async fn balance(&self, ctx: RequestContext<RoleServer>) -> Result<CallToolResult, McpError> {
        self.account_reply(self.platform_for(&ctx), AccountRead::Balance)
            .await
    }

    #[tool(
        description = "Prices and payment terms for buying units, read without an API key: catalog from GET /api/payments/catalog (bundles, plans, prices) and topup_status from GET /payments/topup/status, whose payment block holds the x402 terms, each as served. A part that cannot be read is ok false with its http_status and code. Buys nothing.",
        annotations(read_only_hint = true)
    )]
    async fn topup_pricing(&self) -> Result<CallToolResult, McpError> {
        ok_json(&self.platform.payments.pricing().await)
    }

    #[tool(
        description = "Your top-up limits from GET /api/payments/limits with your API key, as served: topup_allowed, cap_usdc, committed_usdc and remaining_usdc over window_hours with next_release_at, open_intents against open_intents_limit, and prepares_left.",
        annotations(read_only_hint = true)
    )]
    async fn topup_limits(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.account_reply(self.platform_for(&ctx), AccountRead::Limits)
            .await
    }

    #[tool(
        description = "The receipt of one of your top-ups by memo, from GET /api/payments/topups/{memo} with your API key, as served: code and receipt (sku, kind, units, amount, payer, state open, expired, settling, settled or failed, signature and times). A memo outside [A-Za-z0-9_-] is refused before any request.",
        annotations(read_only_hint = true)
    )]
    async fn receipt(
        &self,
        Parameters(a): Parameters<ReceiptArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        self.account_reply(self.platform_for(&ctx), AccountRead::Receipt(a.memo))
            .await
    }

    #[tool(
        description = "Your top-ups, newest first, from GET /api/payments/topups with your API key, as served: topups, each a code and receipt, and next_before. Filter by state or signature; page with limit and before, passing the previous page's next_before.",
        annotations(read_only_hint = true)
    )]
    async fn topups(
        &self,
        Parameters(a): Parameters<TopupsArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let query = TopupsQuery {
            state: a.state,
            limit: a.limit,
            before: a.before,
            signature: a.signature,
        };
        self.account_reply(self.platform_for(&ctx), AccountRead::Topups(query))
            .await
    }

    #[tool(
        description = "Your unit ledger, newest first, from GET /api/payments/ledger with your API key, as served: entries (kind, delta, reason, created_at, and memo and signature for top-ups), total, limit and offset. Page with limit and offset.",
        annotations(read_only_hint = true)
    )]
    async fn history(
        &self,
        Parameters(a): Parameters<HistoryArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let query = HistoryQuery {
            limit: a.limit,
            offset: a.offset,
        };
        self.account_reply(self.platform_for(&ctx), AccountRead::History(query))
            .await
    }

    #[tool(
        description = "Start a signal endpoint from a converged run you own: it scores trades with the run's trained consensus kernel and per-venue baselines. mode replay scores the window t0_us to t1_us of recorded trades, at most 6 hours by default, for one charge of 10 compute tokens. mode live scores new trades as your collectors write them: every venue of the run must be a running collector binding that writes at least every 30 s, else a VENUE_* refusal; it costs 10 compute tokens per UTC day, the first at creation, and a day that cannot be charged pauses it. At most 3 open endpoints per account, paused ones included; stop one to free a slot. Returns the endpoint and stream: connect to stream.url yourself over WebSocket with subprotocol aetelier.signals.v1 and your API key as Authorization: Bearer; this server never reads the stream. If the call fails without an answer, check signals_list before calling it again."
    )]
    async fn signals_create(
        &self,
        Parameters(a): Parameters<SignalsCreateArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let platform = self.platform_for(&ctx);
        let created = platform.signals.create(&create_endpoint_body(a)).await;
        respond(with_stream(&platform, created))
    }

    #[tool(
        description = "One of your signal endpoints by endpoint_id: mode, status (active, degraded, paused, ended), pause_reason (user, insufficient_compute, venues_stale), model_version, source run, venues, replay window, and stream, the details to connect to its stream yourself.",
        annotations(read_only_hint = true)
    )]
    async fn signals_status(
        &self,
        Parameters(a): Parameters<EndpointIdArg>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let platform = self.platform_for(&ctx);
        let endpoint = platform.signals.get(&a.endpoint_id).await;
        respond(with_stream(&platform, endpoint))
    }

    #[tool(
        description = "Your account's signal endpoints, each with its status and stream connection details. Endpoints created with any API key of your account are listed; other accounts' endpoints never are.",
        annotations(read_only_hint = true)
    )]
    async fn signals_list(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let platform = self.platform_for(&ctx);
        let list = platform.signals.list().await;
        respond(list.map(|mut list| {
            add_stream_connections(&platform.config.signals_url, &mut list);
            list
        }))
    }

    #[tool(
        description = "Pause one of your live signal endpoints by endpoint_id: scoring and the daily charge stop until signals_resume. The endpoint_id and stream stay the same, and it still counts toward the 3 open endpoints. A replay cannot be paused."
    )]
    async fn signals_pause(
        &self,
        Parameters(a): Parameters<EndpointIdArg>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let platform = self.platform_for(&ctx);
        let paused = platform.signals.pause(&a.endpoint_id).await;
        respond(with_stream(&platform, paused))
    }

    #[tool(
        description = "Resume one of your paused live signal endpoints by endpoint_id, whether you paused it or the service did (pause_reason insufficient_compute or venues_stale). The current UTC day is charged first unless already paid, 10 compute tokens, and the call is refused without the balance. Returns the endpoint and stream."
    )]
    async fn signals_resume(
        &self,
        Parameters(a): Parameters<EndpointIdArg>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let platform = self.platform_for(&ctx);
        let resumed = platform.signals.resume(&a.endpoint_id).await;
        respond(with_stream(&platform, resumed))
    }

    #[tool(
        description = "Stop one of your signal endpoints by endpoint_id: it is deleted and its stream closes. Final: a stopped endpoint cannot be resumed; create a new one."
    )]
    async fn signals_stop(
        &self,
        Parameters(a): Parameters<EndpointIdArg>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(self.platform_for(&ctx).signals.delete(&a.endpoint_id).await)
    }

    #[tool(
        description = "Every unit price in one read, without an API key: action_rates (the units one action costs, such as a collector-day, a fit or a swarm member-round), tokens_per_usd, the bundles on sale and the signup grant, from GET /api/payments/catalog, as served. Buys and charges nothing.",
        annotations(read_only_hint = true)
    )]
    async fn rates(&self) -> Result<CallToolResult, McpError> {
        ok_json(&self.platform.payments.rates().await)
    }

    #[tool(
        description = "What a swarm run costs before it is created: cost_compute is rate x members x rounds_max, with the rate read from action_rates.swarm_round_compute of the payments catalog. With an API key it adds balance_compute, affordable and short_by. Creates and charges nothing.",
        annotations(read_only_hint = true)
    )]
    async fn swarm_quote(
        &self,
        Parameters(a): Parameters<SwarmQuoteArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        ok_json(
            &self
                .platform_for(&ctx)
                .swarm_quote(a.members, a.rounds_max)
                .await,
        )
    }

    #[tool(
        description = "Create a distributed-learning swarm run from a SwarmSpec and launch its learners on the platform (sandbox launch; the server caps members and refuses a spec above the cap). Spends compute units: refused with INSUFFICIENT_COMPUTE_TOKENS while the balance is below rate x members x rounds_max, and debited that amount once, when the run converges. Call swarm_quote first. Returns swarm_id, status, admission and resolved_spec as served; read progress with swarm_status and swarm_rounds."
    )]
    async fn create_swarm(
        &self,
        Parameters(a): Parameters<CreateSwarmArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let spec = Value::Object(a.spec);
        respond(self.platform_for(&ctx).overmind.create_swarm(&spec).await)
    }

    #[tool(
        description = "Your latest swarm runs, from GET /api/swarms with your API key, as served: swarm_id, status, terminal, reason, rounds_done against rounds_max, members and times.",
        annotations(read_only_hint = true)
    )]
    async fn list_swarms(
        &self,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(self.platform_for(&ctx).overmind.list_swarms().await)
    }

    #[tool(
        description = "One of your swarm runs by swarm_id, from GET /api/swarms/{swarm_id}, as served: status, terminal, reason, rounds_done against rounds_max, each member and the topology audit, which holds the resolved spec. Poll it until terminal is true.",
        annotations(read_only_hint = true)
    )]
    async fn swarm_status(
        &self,
        Parameters(a): Parameters<SwarmIdArg>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(
            self.platform_for(&ctx)
                .overmind
                .get_swarm(&a.swarm_id)
                .await,
        )
    }

    #[tool(
        description = "Per-round metrics of one of your swarm runs, from GET /api/swarms/{swarm_id}/rounds, as served: round, started_at, closed_at, missing members and disagreement. A limit outside 1 to 1000 is refused before any request.",
        annotations(read_only_hint = true)
    )]
    async fn swarm_rounds(
        &self,
        Parameters(a): Parameters<SwarmRoundsArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(
            self.platform_for(&ctx)
                .overmind
                .rounds(&a.swarm_id, a.limit)
                .await,
        )
    }

    #[tool(
        description = "Abort one of your running swarm runs by swarm_id, with POST /api/swarms/{swarm_id}/abort: its learners are told to stop. An aborted run is not debited."
    )]
    async fn abort_swarm(
        &self,
        Parameters(a): Parameters<SwarmIdArg>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        respond(
            self.platform_for(&ctx)
                .overmind
                .abort_swarm(&a.swarm_id)
                .await,
        )
    }

    async fn account_reply(
        &self,
        platform: Platform,
        read: AccountRead,
    ) -> Result<CallToolResult, McpError> {
        let reply = match platform.payments.account(&read).await {
            Ok(served) => served,
            Err(error) if error.is::<MissingApiKey>() => missing_api_key(self.hosted),
            Err(error) => payments::refusal(&error),
        };
        ok_json(&reply)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for AetelierMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "aetelier-mcp",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "Operate Aetelier — A Quant Research Infrastructure for Agents — with your API key: deploy and manage \
                 data collectors, query the exchange colocation oracle, audit data governance \
                 (completeness + quality), fit/serve Hawkes models, and request, check and \
                 download Clarion attestations of your traces. Backend errors come back as JSON \
                 so you can adapt — e.g. loosen the fit tolerance after a non-converged fit. \
                 A refusal by a service is ok false with error and http_status, plus code, \
                 category, kind, need, have, topup, docs_url and retry_after when it sends \
                 them: branch on code, never on error. \
                 Units are never bought through this server: buy_units returns the payment \
                 terms and the aetelier-ledger-cli steps that buy them on your own machine, \
                 where your wallet key lives. topup_pricing reads prices and terms without a \
                 key; balance, topup_limits, receipt, topups and history read your own account. \
                 Signals: signals_create starts an endpoint from a converged run you own, \
                 signals_status and signals_list monitor it, signals_pause and signals_resume \
                 hold and restart a live one, signals_stop ends it; every answer but \
                 signals_stop's carries stream, the details to connect to the stream yourself, \
                 since this server never reads it. \
                 rates lists what each action costs in units; swarm_quote prices a swarm run \
                 before create_swarm spends compute units.",
            )
    }
}

fn ok_json<T: serde::Serialize>(v: &T) -> Result<CallToolResult, McpError> {
    let s = serde_json::to_string_pretty(v)
        .map_err(|e| McpError::internal_error(e.to_string(), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(s)]))
}

fn with_stream(platform: &Platform, endpoint: anyhow::Result<Value>) -> anyhow::Result<Value> {
    endpoint.map(|mut endpoint| {
        add_stream_connection(&platform.config.signals_url, &mut endpoint);
        endpoint
    })
}

fn respond<T: serde::Serialize>(r: anyhow::Result<T>) -> Result<CallToolResult, McpError> {
    match r {
        Ok(v) => ok_json(&v),
        Err(e) => ok_json(&refusal(&e)),
    }
}

fn refusal(e: &anyhow::Error) -> Value {
    match e.downcast_ref::<BackendError>() {
        Some(backend) => backend.refusal(e.to_string()),
        None => json!({ "ok": false, "error": e.to_string() }),
    }
}

fn missing_api_key(hosted: bool) -> Value {
    json!({
        "ok": false,
        "error": if hosted { HTTP_MISSING_KEY } else { STDIO_MISSING_KEY },
        "code": API_KEY_MISSING,
    })
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.trim().split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

async fn require_api_key(request: Request, next: Next) -> Response {
    if bearer_token(request.headers()).is_some() {
        return next.run(request).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        axum::Json(missing_api_key(true)),
    )
        .into_response()
}

fn listen_addr(args: &[String], env: Option<String>) -> anyhow::Result<SocketAddr> {
    let raw = match args {
        [] => env.unwrap_or_else(|| DEFAULT_LISTEN.to_string()),
        [flag, addr] if flag == "--listen" => addr.clone(),
        _ => anyhow::bail!("{USAGE}"),
    };
    raw.parse()
        .map_err(|e| anyhow::anyhow!("invalid listen address {raw:?}: {e}"))
}

fn allowed_hosts(env: Option<String>) -> Vec<String> {
    let split = |raw: &str| -> Vec<String> {
        raw.split(',')
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map(str::to_string)
            .collect()
    };
    let hosts = split(env.as_deref().unwrap_or(DEFAULT_ALLOWED_HOSTS));
    if hosts.is_empty() {
        split(DEFAULT_ALLOWED_HOSTS)
    } else {
        hosts
    }
}

fn http_router(
    platform: Platform,
    hosts: Vec<String>,
) -> (
    Router,
    rmcp::transport::streamable_http_server::StreamableHttpServerConfig,
) {
    let mut config = StreamableHttpServerConfig::default().with_allowed_hosts(hosts);
    config.legacy_session_mode = false;
    let service = StreamableHttpService::new(
        move || Ok(AetelierMcp::new(platform.clone(), true)),
        Arc::new(NeverSessionManager::default()),
        config.clone(),
    );
    let router = Router::new()
        .route_service("/mcp", service)
        .route_layer(middleware::from_fn(require_api_key))
        .route("/healthz", get(|| async { "ok" }));
    (router, config)
}

async fn serve_stdio() -> anyhow::Result<()> {
    let service = AetelierMcp::new(Platform::from_env(), false)
        .serve(stdio())
        .await?;
    service.waiting().await?;
    Ok(())
}

async fn serve_http(addr: SocketAddr) -> anyhow::Result<()> {
    let mut config = Config::from_env();
    config.api_key.clear();
    let hosts = allowed_hosts(std::env::var("AETELIER_MCP_ALLOWED_HOSTS").ok());
    let (router, http_config) = http_router(Platform::new(config), hosts);
    let cancel = http_config.cancellation_token.clone();
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "aetelier-mcp listening");
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            cancel.cancel();
        })
        .await?;
    Ok(())
}

async fn shutdown_signal() {
    let interrupt = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = interrupt => {}
        _ = terminate => {}
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => serve_stdio().await,
        Some("serve") => {
            serve_http(listen_addr(
                &args[1..],
                std::env::var("AETELIER_MCP_LISTEN").ok(),
            )?)
            .await
        }
        Some("--version") | Some("-V") => {
            println!("aetelier-mcp {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some(_) => anyhow::bail!("{USAGE}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    use tower::ServiceExt as _;

    fn platform() -> Platform {
        Platform::new(Config::from_lookup(|name| {
            (name == "AETELIER_URL").then(|| "http://127.0.0.1:9".to_string())
        }))
    }

    fn router() -> Router {
        http_router(platform(), vec!["aetelier.xyz".into()]).0
    }

    fn mcp_post(body: Value, key: Option<&str>) -> HttpRequest<Body> {
        let mut req = HttpRequest::post("/mcp")
            .header(header::HOST, "aetelier.xyz")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream");
        if let Some(key) = key {
            req = req.header(header::AUTHORIZATION, format!("Bearer {key}"));
        }
        req.body(Body::from(body.to_string())).unwrap()
    }

    async fn rpc_result(resp: Response) -> Value {
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        let json = text
            .lines()
            .find_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .unwrap_or(text.trim());
        let message: Value = serde_json::from_str(json).unwrap();
        message["result"].clone()
    }

    fn initialize() -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" }
            }
        })
    }

    #[test]
    fn the_server_exposes_forty_three_tools() {
        assert_eq!(AetelierMcp::tool_router().list_all().len(), 43);
    }

    #[test]
    fn the_signals_reads_are_read_only_and_the_writes_are_not() {
        let tools = AetelierMcp::tool_router().list_all();
        let read_only = |name: &str| {
            tools
                .iter()
                .find(|tool| tool.name == name)
                .unwrap_or_else(|| panic!("no tool {name}"))
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.read_only_hint)
                .unwrap_or(false)
        };
        assert!(read_only("signals_status"));
        assert!(read_only("signals_list"));
        assert!(!read_only("signals_create"));
        assert!(!read_only("signals_pause"));
        assert!(!read_only("signals_resume"));
        assert!(!read_only("signals_stop"));
    }

    #[test]
    fn a_create_call_sends_the_window_only_when_both_bounds_are_given() {
        let body =
            |arguments: Value| create_endpoint_body(serde_json::from_value(arguments).unwrap());
        let replay = body(json!({
            "mode": "replay",
            "source_swarm_id": "run-1",
            "t0_us": 1_000_000,
            "t1_us": 2_000_000,
        }));
        assert_eq!(replay.mode, SignalMode::Replay);
        assert_eq!(replay.source_swarm_id, "run-1");
        assert_eq!(
            replay.replay,
            Some(ReplayWindow {
                t0_us: 1_000_000,
                t1_us: 2_000_000
            })
        );
        let live = body(json!({ "mode": "live", "source_swarm_id": "run-1" }));
        assert_eq!(live.mode, SignalMode::Live);
        assert_eq!(live.replay, None);
        let half = body(json!({ "mode": "replay", "source_swarm_id": "run-1", "t0_us": 1 }));
        assert_eq!(half.replay, None);
        assert!(serde_json::from_value::<SignalsCreateArgs>(
            json!({ "mode": "forward", "source_swarm_id": "run-1" })
        )
        .is_err());
    }

    #[tokio::test]
    async fn a_signals_call_with_an_id_that_is_not_one_path_segment_is_refused_before_any_request()
    {
        for name in [
            "signals_status",
            "signals_pause",
            "signals_resume",
            "signals_stop",
        ] {
            let result =
                stdio_result(tool_call(name, json!({ "endpoint_id": "../endpoints" }))).await;
            assert_eq!(
                reply(&result),
                refused("invalid id \"../endpoints\": must be a single non-empty path segment"),
                "{name}"
            );
        }
    }

    #[test]
    fn buy_units_is_read_only_and_says_it_does_not_buy() {
        let tool = AetelierMcp::tool_router()
            .list_all()
            .into_iter()
            .find(|tool| tool.name == "buy_units")
            .unwrap();
        let description = tool.description.as_deref().unwrap_or_default();
        assert!(description.starts_with("Does not buy units"));
        assert!(description.contains("Aetelier hosts no wallet keys"));
        let annotations = tool.annotations.as_ref().unwrap();
        assert_eq!(annotations.read_only_hint, Some(true));
    }

    fn buy_units_call(sku: &str) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "buy_units", "arguments": { "sku": sku } }
        })
    }

    async fn stdio_result(call: Value) -> Value {
        stdio_result_with(platform(), call).await
    }

    async fn stdio_result_with(platform: Platform, call: Value) -> Value {
        let (client, server) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move {
            if let Ok(running) = AetelierMcp::new(platform, false).serve(server).await {
                let _ = running.waiting().await;
            }
        });
        let (read, mut write) = tokio::io::split(client);
        let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        for message in [initialize(), initialized, call.clone()] {
            write
                .write_all(format!("{message}\n").as_bytes())
                .await
                .unwrap();
        }
        let mut lines = tokio::io::BufReader::new(read).lines();
        while let Some(line) = lines.next_line().await.unwrap() {
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == call["id"] {
                return message["result"].clone();
            }
        }
        panic!("the stdio transport closed before answering {call}");
    }

    #[tokio::test]
    async fn buy_units_answers_the_same_over_the_stdio_transport_and_http() {
        for sku in ["data_100", "data 100"] {
            let stdio = stdio_result(buy_units_call(sku)).await;
            let http = rpc_result(
                router()
                    .oneshot(mcp_post(buy_units_call(sku), Some("k")))
                    .await
                    .unwrap(),
            )
            .await;
            assert_eq!(stdio, http, "{sku}");
            let text = stdio["content"][0]["text"].as_str().unwrap();
            let reply: Value = serde_json::from_str(text).unwrap();
            assert_eq!(reply["purchase"], "not_performed", "{sku}");
            assert_eq!(reply["reason"], "buying_is_local_only", "{sku}");
            assert_eq!(reply["note"], aetelier_mcp_core::payments::NOTE, "{sku}");
        }
    }

    #[tokio::test]
    async fn http_buy_units_answers_without_buying_and_never_echoes_the_callers_key() {
        let result = rpc_result(
            router()
                .oneshot(mcp_post(buy_units_call("data_100"), Some("caller-secret")))
                .await
                .unwrap(),
        )
        .await;
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("caller-secret"));
        let reply: Value = serde_json::from_str(text).unwrap();
        assert_eq!(reply["purchase"], "not_performed");
        assert_eq!(reply["note"], aetelier_mcp_core::payments::NOTE);
        assert_eq!(
            reply["payment_terms"],
            json!({ "unavailable": "payments unreachable" })
        );
        let steps = reply["cli_steps"].as_array().unwrap();
        let buy = steps.last().unwrap()["run"].as_array().unwrap();
        assert!(buy
            .last()
            .and_then(Value::as_str)
            .unwrap()
            .starts_with("aetelier-ledger-cli buy data_100 --network mainnet --yes"));
    }

    const READ_TOOLS: [&str; 6] = [
        "balance",
        "topup_pricing",
        "topup_limits",
        "receipt",
        "topups",
        "history",
    ];
    const MEMO: &str = "00000000000040008000000000000001";

    fn keyed_platform(key: &str) -> Platform {
        Platform::new(Config::from_lookup(|name| match name {
            "AETELIER_URL" => Some("http://127.0.0.1:9".to_string()),
            "AETELIER_API_KEY" => Some(key.to_string()),
            _ => None,
        }))
    }

    fn tool_call(name: &str, arguments: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        })
    }

    fn reply(result: &Value) -> Value {
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    fn unreachable() -> Value {
        json!({ "ok": false, "error": "payments unreachable" })
    }

    fn refused(error: &str) -> Value {
        json!({ "ok": false, "error": error })
    }

    fn payment_reads() -> Vec<(Value, Value)> {
        vec![
            (tool_call("balance", json!({})), unreachable()),
            (
                tool_call("topup_pricing", json!({})),
                json!({ "catalog": unreachable(), "topup_status": unreachable() }),
            ),
            (tool_call("topup_limits", json!({})), unreachable()),
            (tool_call("receipt", json!({ "memo": MEMO })), unreachable()),
            (
                tool_call(
                    "topups",
                    json!({ "state": "settled", "limit": 5, "before": "2025-01-31T23:59:59Z" }),
                ),
                unreachable(),
            ),
            (
                tool_call("history", json!({ "limit": 10, "offset": 20 })),
                unreachable(),
            ),
            (
                tool_call("receipt", json!({ "memo": "../limits" })),
                refused("invalid memo: 1 to 64 characters of [A-Za-z0-9_-], as aetelier-ledger-cli buy prints it on its memo: line"),
            ),
            (
                tool_call("topups", json!({ "state": "refunded" })),
                refused("invalid state: one of open, expired, settling, settled, failed"),
            ),
            (
                tool_call("topups", json!({ "limit": 0 })),
                refused("invalid limit 0: 1 to 100"),
            ),
            (
                tool_call("history", json!({ "limit": 201 })),
                refused("invalid limit 201: 1 to 200"),
            ),
        ]
    }

    #[test]
    fn the_payment_read_tools_are_read_only() {
        let tools = AetelierMcp::tool_router().list_all();
        for name in READ_TOOLS {
            let tool = tools
                .iter()
                .find(|tool| tool.name == name)
                .unwrap_or_else(|| panic!("no tool {name}"));
            let annotations = tool.annotations.as_ref().unwrap();
            assert_eq!(annotations.read_only_hint, Some(true), "{name}");
        }
    }

    #[test]
    fn a_missing_key_names_aetelier_api_key_over_stdio_and_the_bearer_over_http() {
        assert_eq!(
            missing_api_key(false),
            json!({
                "ok": false,
                "error": "missing API key: set AETELIER_API_KEY to an API key from the webapp (Settings → Security)",
                "code": "API_KEY_MISSING"
            })
        );
        assert_eq!(
            missing_api_key(true),
            json!({
                "ok": false,
                "error": "missing API key: send Authorization: Bearer <API key>",
                "code": "API_KEY_MISSING"
            })
        );
    }

    #[test]
    fn a_tool_refusal_keeps_the_status_the_wait_the_code_and_the_shortfall() {
        let backend = BackendError {
            retry_after: Some(30),
            ..BackendError::from_body(
                "overdex",
                402,
                r#"{"code":"INSUFFICIENT_COMPUTE_TOKENS","error":"this fit costs 2 compute tokens; your balance is 0","category":"units","kind":"compute","need":2,"have":0,"topup":{"sku":"compute_100","units":100,"price_usdc":"1.0","catalog_url":"https://aetelier.xyz/api/payments/catalog"},"docs_url":"https://aetelier.xyz/docs/help/errors/#insufficient-compute-tokens"}"#,
            )
        };
        let result = respond::<Value>(Err(backend.into())).unwrap();
        assert_eq!(
            reply(&serde_json::to_value(result).unwrap()),
            json!({
                "ok": false,
                "error": "overdex 402: this fit costs 2 compute tokens; your balance is 0",
                "http_status": 402,
                "retry_after": 30,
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
            })
        );
        let wrapped = anyhow::Error::from(BackendError::from_body(
            "overseer",
            429,
            r#"{"code":"RATE_LIMITED","error":"too many requests"}"#,
        ))
        .context("overseer request");
        assert_eq!(
            refusal(&wrapped),
            json!({ "ok": false, "error": "overseer request", "http_status": 429, "code": "RATE_LIMITED" })
        );
        assert_eq!(
            refusal(&anyhow::anyhow!("overdex request")),
            json!({ "ok": false, "error": "overdex request" })
        );
    }

    #[tokio::test]
    async fn keyed_reads_over_stdio_without_a_key_name_aetelier_api_key() {
        for (call, expected) in payment_reads() {
            let without_key = if expected == unreachable() {
                missing_api_key(false)
            } else {
                expected
            };
            assert_eq!(
                reply(&stdio_result(call.clone()).await),
                without_key,
                "{call}"
            );
        }
    }

    #[tokio::test]
    async fn payment_reads_answer_the_same_over_stdio_and_http_and_never_echo_the_key() {
        let key = "caller-secret-key";
        let mut runs = Vec::new();
        for (call, expected) in payment_reads() {
            runs.push(tokio::spawn(async move {
                let stdio = stdio_result_with(keyed_platform(key), call.clone()).await;
                let http = rpc_result(
                    router()
                        .oneshot(mcp_post(call.clone(), Some(key)))
                        .await
                        .unwrap(),
                )
                .await;
                (call, expected, stdio, http)
            }));
        }
        for run in runs {
            let (call, expected, stdio, http) = run.await.unwrap();
            assert_eq!(stdio, http, "{call}");
            assert!(!stdio.to_string().contains(key), "{call}");
            assert_eq!(reply(&stdio), expected, "{call}");
        }
    }

    #[test]
    fn bearer_tokens_are_read_case_insensitively_and_trimmed() {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "bearer  abc ".parse().unwrap());
        assert_eq!(bearer_token(&headers), Some("abc"));
        headers.insert(header::AUTHORIZATION, "Basic abc".parse().unwrap());
        assert_eq!(bearer_token(&headers), None);
        headers.insert(header::AUTHORIZATION, "Bearer ".parse().unwrap());
        assert_eq!(bearer_token(&headers), None);
        assert_eq!(bearer_token(&HeaderMap::new()), None);
    }

    #[test]
    fn the_listen_address_comes_from_the_flag_then_the_environment_then_the_default() {
        let parse = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert_eq!(listen_addr(&[], None).unwrap(), parse(DEFAULT_LISTEN));
        assert_eq!(
            listen_addr(&[], Some("0.0.0.0:9000".into())).unwrap(),
            parse("0.0.0.0:9000")
        );
        assert_eq!(
            listen_addr(
                &["--listen".into(), "0.0.0.0:8330".into()],
                Some("192.0.2.1:1".into())
            )
            .unwrap(),
            parse("0.0.0.0:8330")
        );
        assert!(listen_addr(&["--port".into()], None).is_err());
        assert!(listen_addr(&[], Some("nope".into())).is_err());
    }

    #[test]
    fn allowed_hosts_split_on_commas_and_default_to_loopback() {
        assert_eq!(
            allowed_hosts(Some(" aetelier.xyz, localhost ,".into())),
            vec!["aetelier.xyz", "localhost"]
        );
        assert_eq!(allowed_hosts(None), vec!["localhost", "127.0.0.1", "::1"]);
        assert_eq!(
            allowed_hosts(Some(" , ".into())),
            vec!["localhost", "127.0.0.1", "::1"]
        );
    }

    #[tokio::test]
    async fn http_refuses_a_request_without_an_api_key() {
        let resp = router()
            .oneshot(mcp_post(initialize(), None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(resp.headers()[header::WWW_AUTHENTICATE], "Bearer");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, missing_api_key(true));
    }

    #[tokio::test]
    async fn http_health_needs_no_key() {
        let resp = router()
            .oneshot(HttpRequest::get("/healthz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn http_refuses_a_host_outside_the_allow_list() {
        let mut req = mcp_post(initialize(), Some("k"));
        req.headers_mut()
            .insert(header::HOST, "attacker.test".parse().unwrap());
        let resp = router().oneshot(req).await.unwrap();
        assert!(resp.status().is_client_error(), "{}", resp.status());
    }

    #[tokio::test]
    async fn http_initializes_and_lists_every_tool_for_a_keyed_caller() {
        let init = rpc_result(
            router()
                .oneshot(mcp_post(initialize(), Some("k")))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(init["serverInfo"]["name"], "aetelier-mcp");
        let list = rpc_result(
            router()
                .oneshot(mcp_post(
                    json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
                    Some("k"),
                ))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(list["tools"].as_array().map(Vec::len), Some(43));
    }

    #[tokio::test]
    async fn http_tools_run_with_the_callers_key_and_not_the_servers() {
        let call = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "platform_health", "arguments": {} }
        });
        let result = rpc_result(router().oneshot(mcp_post(call, Some("k"))).await.unwrap()).await;
        let text = result["content"][0]["text"].as_str().unwrap();
        let health: Value = serde_json::from_str(text).unwrap();
        assert_ne!(health["api_key"], aetelier_mcp_core::NO_API_KEY);
        assert!(health["api_key"].as_str().unwrap().starts_with("error"));
    }
    const SWARM_READ_TOOLS: [&str; 5] = [
        "rates",
        "swarm_quote",
        "list_swarms",
        "swarm_status",
        "swarm_rounds",
    ];

    async fn stdio_reply(name: &str, arguments: Value) -> Value {
        reply(&stdio_result(tool_call(name, arguments)).await)
    }

    #[test]
    fn the_rates_and_swarm_reads_are_read_only_and_the_spending_tools_are_not() {
        let tools = AetelierMcp::tool_router().list_all();
        let find = |name: &str| {
            tools
                .iter()
                .find(|tool| tool.name == name)
                .unwrap_or_else(|| panic!("no tool {name}"))
        };
        for name in SWARM_READ_TOOLS {
            let annotations = find(name).annotations.as_ref().unwrap();
            assert_eq!(annotations.read_only_hint, Some(true), "{name}");
        }
        for name in ["create_swarm", "abort_swarm"] {
            let read_only = find(name)
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.read_only_hint);
            assert_ne!(read_only, Some(true), "{name}");
        }
        let create = find("create_swarm")
            .description
            .as_deref()
            .unwrap_or_default();
        assert!(create.contains("Spends compute units"));
        assert!(create.contains("swarm_quote"));
    }

    #[test]
    fn create_swarm_takes_the_spec_as_a_json_object() {
        let tools = AetelierMcp::tool_router().list_all();
        let create = tools
            .iter()
            .find(|tool| tool.name == "create_swarm")
            .unwrap();
        let schema = serde_json::to_value(&create.input_schema).unwrap();
        assert_eq!(schema["required"], json!(["spec"]));
        assert_eq!(schema["properties"]["spec"]["type"], "object");
    }

    #[tokio::test]
    async fn rates_and_a_quote_answer_a_refusal_when_payments_cannot_be_read() {
        for (name, arguments) in [
            ("rates", json!({})),
            ("swarm_quote", json!({ "members": 4, "rounds_max": 500 })),
        ] {
            let reply = stdio_reply(name, arguments).await;
            assert_eq!(reply["ok"], false, "{name}");
            assert!(reply["error"].as_str().is_some(), "{name}");
        }
    }

    #[tokio::test]
    async fn swarm_arguments_are_checked_before_any_request() {
        let rounds = stdio_reply("swarm_rounds", json!({ "swarm_id": "s1", "limit": 0 })).await;
        assert_eq!(
            rounds,
            json!({ "ok": false, "error": "invalid limit 0: 1 to 1000" })
        );
        for name in ["swarm_status", "abort_swarm"] {
            let reply = stdio_reply(name, json!({ "swarm_id": "a/b" })).await;
            assert_eq!(reply["ok"], false, "{name}");
            assert!(
                reply["error"].as_str().unwrap().starts_with("invalid id"),
                "{name}: {reply}"
            );
        }
    }

    #[tokio::test]
    async fn create_swarm_reports_an_unreachable_service_without_echoing_the_key() {
        let call = tool_call(
            "create_swarm",
            json!({ "spec": { "mode": "central", "members": 2 } }),
        );
        let result = rpc_result(
            router()
                .oneshot(mcp_post(call, Some("caller-secret")))
                .await
                .unwrap(),
        )
        .await;
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("caller-secret"));
        assert_eq!(reply(&result)["ok"], false);
    }

    fn deploy_args(arguments: Value) -> DeployCollectorArgs {
        serde_json::from_value(arguments).unwrap()
    }

    #[test]
    fn deploy_collector_defaults_to_a_bring_your_own_market_worker() {
        let (spec, kind) = deploy_plan(deploy_args(
            json!({ "exchange": "binance", "symbols": ["BTCUSDT"] }),
        ))
        .unwrap();
        assert_eq!(kind, "market");
        assert!(!spec.managed);
        assert_eq!(spec.symbols, vec!["BTCUSDT".to_string()]);
    }

    #[test]
    fn deploy_collector_forwards_managed_and_an_explicit_kind() {
        let (spec, kind) = deploy_plan(deploy_args(json!({
            "exchange": "binance",
            "symbols": ["BTCUSDT"],
            "managed": true,
            "kind": "data"
        })))
        .unwrap();
        assert!(spec.managed);
        assert_eq!(kind, "data");
    }

    #[test]
    fn deploy_collector_schema_describes_kind_managed_and_one_symbol() {
        let tools = AetelierMcp::tool_router().list_all();
        let deploy = tools
            .iter()
            .find(|tool| tool.name == "deploy_collector")
            .unwrap();
        let schema = serde_json::to_value(&deploy.input_schema).unwrap();
        let properties = &schema["properties"];
        let kind = properties["kind"]["description"].as_str().unwrap();
        assert!(kind.starts_with("\"market\" (default)"), "{kind}");
        assert!(kind.contains("\"data\": a raw DataWorker"), "{kind}");
        let managed = properties["managed"]["description"].as_str().unwrap();
        assert!(managed.contains("TIER_TOO_LOW"), "{managed}");
        assert!(managed.contains("false (default)"), "{managed}");
        let symbols = properties["symbols"]["description"].as_str().unwrap();
        assert!(symbols.starts_with("Exactly one symbol"), "{symbols}");
        let required = schema["required"].as_array().unwrap();
        assert!(!required.contains(&json!("managed")));
        assert!(!required.contains(&json!("kind")));
        let description = deploy.description.as_deref().unwrap();
        assert!(!description.starts_with("Register a remote (bring-your-own)"));
        assert!(description.contains("managed true"), "{description}");
    }

    #[test]
    fn search_instruments_is_a_read_only_tool_named_by_deploy_collector() {
        let tools = AetelierMcp::tool_router().list_all();
        let tool = |name: &str| tools.iter().find(|tool| tool.name == name).unwrap();
        let search = tool("search_instruments");
        let hint = search.annotations.as_ref().and_then(|a| a.read_only_hint);
        assert_eq!(hint, Some(true));
        let schema = serde_json::to_value(&search.input_schema).unwrap();
        for name in ["q", "venue", "market_type", "limit"] {
            assert!(
                schema["properties"][name]["description"].is_string(),
                "{name}"
            );
        }
        let schema = serde_json::to_value(&tool("deploy_collector").input_schema).unwrap();
        let symbols = schema["properties"]["symbols"]["description"]
            .as_str()
            .unwrap();
        assert!(symbols.contains("BASE/QUOTE"), "{symbols}");
        assert!(symbols.contains("search_instruments"), "{symbols}");
    }

    #[tokio::test]
    async fn deploy_collector_refuses_anything_but_one_symbol_before_any_request() {
        for symbols in [json!([]), json!(["BTCUSDT", "ETHUSDT"])] {
            let reply = stdio_reply(
                "deploy_collector",
                json!({ "exchange": "binance", "symbols": symbols }),
            )
            .await;
            assert_eq!(
                reply,
                json!({
                    "ok": false,
                    "error": ONE_SYMBOL_PER_COLLECTOR,
                    "code": "INVALID_ARGUMENT"
                }),
                "{symbols}"
            );
        }
    }

    fn deploy_reply(arguments: Value) -> Value {
        match deploy_plan(deploy_args(arguments)) {
            Ok(_) => json!({ "ok": true }),
            Err(refused) => refused,
        }
    }

    fn resolve<'a>(schema: &'a Value, node: &'a Value) -> &'a Value {
        match node["$ref"].as_str() {
            Some(reference) => {
                let name = reference.rsplit('/').next().unwrap();
                resolve(schema, &schema["$defs"][name])
            }
            None => node,
        }
    }

    fn strings(schema: &Value, node: &Value, out: &mut Vec<String>) {
        let node = resolve(schema, node);
        if let Some(s) = node["const"].as_str() {
            out.push(s.to_owned());
        }
        if let Some(items) = node["enum"].as_array() {
            out.extend(items.iter().filter_map(|i| i.as_str().map(str::to_owned)));
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(items) = node[key].as_array() {
                for item in items {
                    strings(schema, item, out);
                }
            }
        }
    }

    fn deploy_schema() -> Value {
        let tools = AetelierMcp::tool_router().list_all();
        let deploy = tools
            .iter()
            .find(|tool| tool.name == "deploy_collector")
            .unwrap();
        serde_json::to_value(&deploy.input_schema).unwrap()
    }

    #[test]
    fn deploy_collector_schema_lists_the_sync_modes_and_a_grid_minimum_of_one() {
        let schema = deploy_schema();
        let properties = &schema["properties"];
        let mut modes = Vec::new();
        strings(&schema, &properties["sync_mode"], &mut modes);
        modes.sort();
        assert_eq!(
            modes,
            vec![
                "on_liquidation",
                "on_orderbook",
                "on_slot",
                "on_time",
                "on_trade"
            ]
        );
        let mut frequency = resolve(&schema, &properties["update_frequency"]);
        if let Some(items) = frequency["anyOf"].as_array() {
            frequency = items
                .iter()
                .map(|item| resolve(&schema, item))
                .find(|item| item["properties"].is_object())
                .unwrap();
        }
        assert_eq!(
            frequency["properties"]["value"]["minimum"],
            json!(1),
            "{schema}"
        );
        for name in [
            "liquidations",
            "funding_rates",
            "open_interest",
            "flush_threshold",
        ] {
            assert!(properties[name].is_object(), "{name}");
        }
    }

    #[test]
    fn deploy_collector_carries_sync_args_and_datatype_flags() {
        let (spec, kind) = deploy_plan(deploy_args(json!({
            "exchange": "bybit",
            "symbols": ["BTCUSDT"],
            "sync_mode": "on_liquidation",
            "update_frequency": { "value": 250, "unit": "Millis" },
            "flush_threshold": 2000,
            "liquidations": true,
            "funding_rates": true,
            "open_interest": true
        })))
        .unwrap();
        assert_eq!(kind, "market");
        let sync = spec.sync.unwrap();
        assert_eq!(sync.sync_mode, SyncMode::OnLiquidation);
        assert_eq!(sync.update_frequency.value, 250);
        assert_eq!(sync.flush_threshold, 2000);
        assert!(spec.datatypes.liquidations);
        assert!(spec.datatypes.funding_rates);
        assert!(spec.datatypes.open_interest);
    }

    #[test]
    fn deploy_collector_defaults_the_grid_and_leaves_it_out_for_data() {
        let (spec, _) = deploy_plan(deploy_args(
            json!({ "exchange": "binance", "symbols": ["BTCUSDT"] }),
        ))
        .unwrap();
        assert_eq!(spec.sync, Some(SyncSpec::default()));
        assert!(!spec.datatypes.liquidations);
        let (spec, kind) = deploy_plan(deploy_args(
            json!({ "exchange": "binance", "symbols": ["BTCUSDT"], "kind": "data" }),
        ))
        .unwrap();
        assert_eq!(kind, "data");
        assert_eq!(spec.sync, None);
    }

    #[test]
    fn deploy_collector_refuses_invalid_sync_arguments() {
        let base = |extra: Value| {
            let mut arguments = json!({ "exchange": "bybit", "symbols": ["BTCUSDT"] });
            for (key, value) in extra.as_object().unwrap() {
                arguments[key] = value.clone();
            }
            deploy_reply(arguments)
        };
        let refused =
            |error: &str| json!({ "ok": false, "error": error, "code": "INVALID_ARGUMENT" });
        assert_eq!(
            base(json!({ "sync_mode": "on_slot" })),
            refused(SLOT_SYNC_REFUSED)
        );
        for extra in [
            json!({ "kind": "data", "sync_mode": "on_trade" }),
            json!({ "kind": "data", "update_frequency": { "value": 1, "unit": "Secs" } }),
            json!({ "kind": "data", "flush_threshold": 300 }),
        ] {
            assert_eq!(
                base(extra.clone()),
                refused(SYNC_ARGS_NEED_MARKET),
                "{extra}"
            );
        }
        for flush in [0, 2001] {
            assert_eq!(
                base(json!({ "flush_threshold": flush })),
                refused(FLUSH_THRESHOLD_RANGE),
                "{flush}"
            );
        }
        for extra in [
            json!({ "sync_mode": "on_liquidation" }),
            json!({ "sync_mode": "on_liquidation", "liquidations": false }),
        ] {
            assert_eq!(
                base(extra.clone()),
                refused(LIQUIDATION_SYNC_NEEDS_LIQUIDATIONS),
                "{extra}"
            );
        }
        for flush in [1, 2000] {
            assert_eq!(
                base(json!({ "flush_threshold": flush })),
                json!({ "ok": true })
            );
        }
        assert!(serde_json::from_value::<DeployCollectorArgs>(json!({
            "exchange": "bybit",
            "symbols": ["BTCUSDT"],
            "update_frequency": { "value": 0, "unit": "Millis" }
        }))
        .is_err());
    }
}
