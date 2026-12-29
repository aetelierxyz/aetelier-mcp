# aetelier-mcp

MCP definitions for agentic interaction with Aetelier — A Quant Research Infrastructure for Agents.

`aetelier-mcp` is a lightweight [Model Context Protocol](https://modelcontextprotocol.io)
server that fronts the operational surface of Aetelier — A Quant Research Infrastructure for Agents —
plus a standalone agent that drives it from a natural-language task. Any MCP
client reaches it with an Aetelier API key, either over stdio by launching the
binary or over Streamable HTTP at the hosted endpoint `https://aetelier.xyz/mcp`,
and operates the platform: deploy collectors, query exchange colocation, audit
data governance, and fit and serve quantitative models.

## Scope

Eight domains, mapped to the services that already own them:

| Domain         | Backed by                | Capability                                            |
| -------------- | ------------------------ | ----------------------------------------------------- |
| Collectors     | `aetelier-overseer` REST  | deploy, list, status, health, command, stop market-data agents |
| Colocation     | `aetelier-overplex` read service | rank exchanges by AWS-region colocation latency |
| Governance     | `aetelier-overseer` scoped proxy over `aetelier-overwatch` | deployable options, your catalog, per-stream completeness + quality, your recorded datasets |
| Fit & serve    | `aetelier-overdex` server | list datasets, fit a Hawkes model, read it, forecast   |
| Clarion        | gateway → `aetelier-overdex` server | request an attestation of a trace, status, verification report, record download |
| Swarms         | gateway → `aetelier-overdex` overmind server | quote, create, list, status, per-round metrics and abort of distributed-learning runs |
| Units          | `aetelier-overledger` payments | your balance, top-up limits, receipts, top-ups and ledger history with your key; prices, the unit cost of each action, the x402 payment terms, the top-up status and the CLI steps to buy without one; never buys |
| Signals        | `aetelier-overdex` overmind-stream | start, monitor, pause, resume, stop signal endpoints of your converged runs; never reads the stream |

The server holds no state of its own; every tool is a thin HTTP call into a
running service, made with the caller's API key where the service needs one;
`buy_units`, `topup_pricing`, `rates` and `list_cex_options` send none.

> **Design boundary (for contributors).** This is a **client**. All models,
> scoring, and pricing — Hawkes MLE, the colocation score, completeness/quality,
> metering — run inside the backing services and are reached only over their APIs.
> No estimator, scoring, or pricing logic belongs in this repository; do not
> inline or vendor code from the platform's private services here.

## Workspace

```
crates/mcp-core    typed clients for the platform services (config, overseer, overwatch, overdex, overmind, overplex, clarion, payments, signals)
crates/mcp-server  the MCP server binary (aetelier-mcp) — rmcp 3.10, stdio or Streamable HTTP, 43 tools
crates/mcp-agent   the agent binary (aetelier-mcp-agent) — LLM tool-use loop over a configured endpoint, or deterministic policy
scripts/demo.sh    build + run the agent against the live platform
Dockerfile         the hosted server image (aetelier-mcp serve)
```

## Tools

`platform_health` ·
`list_cex_options` · `search_instruments` · `list_collectors` · `deploy_collector` · `collector_status` · `collector_health` · `collector_command` · `stop_collector` ·
`query_colocation` ·
`governance_catalog` · `stream_scorecard` · `governance_datasets` ·
`list_datasets` · `fit_pricing` · `fit_hawkes` · `list_fits` · `get_fit` · `forecast_fit` ·
`clarion_request` · `clarion_status` · `clarion_report` · `clarion_download` ·
`swarm_quote` · `create_swarm` · `list_swarms` · `swarm_status` · `swarm_rounds` · `abort_swarm` ·
`buy_units` · `topup_pricing` · `rates` · `balance` · `topup_limits` · `receipt` · `topups` · `history` ·
`signals_create` · `signals_status` · `signals_list` · `signals_pause` · `signals_resume` · `signals_stop`

`clarion_download` writes `attestation.json`, the released artifacts, `withheld.json`
and the operator's `window.json` to `<dir>/<record_id>/`, checks each file against its
sha256, and returns four shell commands: clone `aetelierxyz/aetelier-clarion` at
`v0.1.0` into `<dir>/aetelier-clarion-v0.1.0` unless it is there, build it, read the
window with `clarion-admin show` from a public RPC, and run `clarion-formulae verify`
with the tag's `formulae` directory. They need `git` and Rust 1.99.0.

`buy_units` never buys, signs or pays, over stdio or HTTP. Buying through MCP only
happens locally, where the agent's own wallet key lives: a security decision by the
Aetelier team, which hosts no wallet keys. The tool reads `GET /api/payments/catalog`
and `GET /payments/topup/status` without a key and returns `purchase: "not_performed"`,
`reason: "buying_is_local_only"`, that note, the sku's bundle (`kind`, `units`,
`price_usdc`), the x402 payment terms as served, the top-up status, links to the
agent recipe and the pricing page, and `cli_steps` for `aetelier-ledger-cli` v0.0.4:
install and verify it, `keygen`, fund the printed address with USDC on Solana mainnet,
set the agent's own `AETELIER_API_KEY`, read `limits`, then
`buy <sku> --network mainnet --yes`. An unknown or invalid sku returns `ok: false`, the
error, `purchase`, `reason`, the note, the links and `valid_skus`, which is
`{"unavailable": "<reason>"}` when the catalog cannot be read. When payments cannot be
reached, the note and `cli_steps` still come back, with the bundle, terms and status each
`{"unavailable": "<reason>"}`. A status served without payment terms, such as `disabled`
or `degraded`, is returned as is, and the terms name it.

The six payment reads are read-only, answer the same over stdio and HTTP and return the
payments service's JSON as served. `topup_pricing` reads `GET /api/payments/catalog` and
`GET /payments/topup/status`, payment block included, without a key, and returns them as
`catalog` and `topup_status`. The others send the caller's key to `AETELIER_PAYMENTS_URL`
and nowhere else: `balance` reads `GET /api/payments/entitlements` (`tokens`, `plan`,
`tier`, `topup_allowed`), `topup_limits` `GET /api/payments/limits`, `receipt`
`GET /api/payments/topups/{memo}`, `topups` `GET /api/payments/topups` with `state`,
`limit` (1 to 100), `before` and `signature`, and `history` `GET /api/payments/ledger` with
`limit` (1 to 200) and `offset`. A memo outside `[A-Za-z0-9_-]`, an unknown state or a
limit out of range is refused before any request. A refusal by the service returns
`ok: false`, the error, its `http_status` and the refusal fields below; a missing key returns
`ok: false` and `code: "API_KEY_MISSING"` with an error that names `AETELIER_API_KEY` over
stdio and the bearer over HTTP.

`rates` reads `GET /api/payments/catalog` without a key and returns `tokens_per_usd`,
`action_rates` (the units one action costs, such as a collector-day, a fit or a swarm
member-round), `bundles` and `signup_grant` as served, so an agent can cost a plan before
it spends. It is read-only.

The swarm tools call the swarm service with the caller's key. `create_swarm` sends the
`spec` object as given to `POST /api/swarms?launch=sandbox`, so the platform runs the
learners, and returns `swarm_id`, `status`, `admission` and `resolved_spec` as served. It
spends compute units: the service refuses with `INSUFFICIENT_COMPUTE_TOKENS` while the
balance is below the run's cost and debits that cost once, when the run converges.
`swarm_quote` is read-only and creates nothing: it multiplies
`action_rates.swarm_round_compute` from the catalog by `members` and `rounds_max`, the
product the service checks the balance against, and with a key adds `balance_compute`,
`affordable` and `short_by`. `list_swarms`, `swarm_status` and `swarm_rounds` (`limit` 1 to
1000) are read-only and return the service's JSON as served; `abort_swarm` stops a running
run, which is then not debited. A swarm id that is not one path segment or a limit out of range is refused before
any request.

### Signals

- What: signal endpoints over a converged run you own; frames stream over WebSocket.
- `replay`: a past window `t0_us` to `t1_us`, at most 6 hours by default; one charge of 10 compute tokens.
- `live`: new trades from your collectors; every venue a running collector binding that writes at least every 30 s, else a `VENUE_*` refusal; 10 compute tokens per UTC day, the first at creation; a day not charged pauses it (`insufficient_compute`).
- Cap: 3 open endpoints per account, paused ones included; `ENDPOINT_CAP` above it.
- Start: `signals_create` with `mode`, `source_swarm_id`, and `t0_us`, `t1_us` for `replay`.
- Monitor: `signals_status` with `endpoint_id`; `signals_list` for every endpoint of your account.
- Pause, resume: `signals_pause`, `signals_resume` with `endpoint_id`; live only; resume charges the current UTC day unless paid.
- Stop: `signals_stop` with `endpoint_id`; final.
- Connect: `stream.url` over WebSocket, subprotocol `aetelier.signals.v1`, header `Authorization: Bearer <API key>`, resume `?since_seq=<last seq>`; this server never reads the stream.
- Without `since_seq`: a replay starts at its first frame, a live endpoint at its newest.
- A replay stays on the stream 15 minutes after it ends, then `STREAM_EXPIRED`; its frames stay readable 7 days at `https://aetelier.xyz/api/convection/endpoints/{endpoint_id}/frames?from_us=&to_us=` (at most one day per read).
- No answer from `signals_create`: check `signals_list` before calling it again.
- Config: `AETELIER_SIGNALS_URL`.

Backend errors come back as JSON (`{"ok":false,"error":...}`) rather than
protocol errors, so an agent observes them and adapts — for example, loosening
the fit tolerance after a non-converged Hawkes fit. A refusal by any service also carries
`http_status`, and each of these the service sent: `code`; `category`, which is `units`
when more units clear it, `access` when no purchase does and `cap` for a limit; `kind`
(`data` or `compute`); `need` and `have`, in units; `topup`, the smallest catalog bundle
that covers the shortfall (`sku`, `units`, `price_usdc`, `catalog_url`), or `null` when no
single bundle does; `docs_url`; and `retry_after`, the seconds its `Retry-After` header
asks for. Branch on `code` and `category`, never on `error`.

## Configuration

Every service is reached through one base URL, the public gateway by default, with
one API key. The per-service URLs exist for running next to the services.

| Variable | Default | Meaning |
| --- | --- | --- |
| `AETELIER_API_KEY` | none | API key from the webapp (Settings → Security), sent as the bearer on every keyed stdio call; `buy_units`, `topup_pricing`, `rates` and `list_cex_options` send none, and `balance`, `topup_limits`, `receipt`, `topups` and `history` answer `API_KEY_MISSING` without it |
| `AETELIER_URL` | `https://aetelier.xyz` | Base URL of every service |
| `AETELIER_OVERSEER_URL`, `AETELIER_OVERDEX_URL`, `AETELIER_OVERWATCH_URL`, `AETELIER_OVERPLEX_URL` | `AETELIER_URL` | Per-service override |
| `AETELIER_OVERMIND_URL` | `AETELIER_URL` + `/overmind` | Base of the swarm service the swarm tools call |
| `AETELIER_PAYMENTS_URL` | `AETELIER_URL` | Base of the payments service: the catalog and top-up status `buy_units`, `topup_pricing`, `rates` and `swarm_quote` read with no key, and the reads sent with the key |
| `AETELIER_PUBLIC_URL` | `AETELIER_URL` | Base of the file URLs `clarion_download` returns over HTTP |
| `AETELIER_SIGNALS_URL` | `https://signals.aetelier.xyz` | Signals service and base of `stream.url`; not moved by `AETELIER_URL`; must be reachable by the agent |
| `AETELIER_CLARION_DIR` | `clarion-records` | Where `clarion_download` writes over stdio |
| `AETELIER_MCP_LISTEN` | `127.0.0.1:8330` | Listen address of `aetelier-mcp serve` |
| `AETELIER_MCP_ALLOWED_HOSTS` | `localhost,127.0.0.1,::1` | `Host` header values `aetelier-mcp serve` accepts |
| `AETELIER_MCP_RETRY_ATTEMPTS` | `3` | Attempts per overseer, overdex, overmind, overwatch, Clarion, payments or signals request, at least 1 |
| `AETELIER_MCP_RETRY_BASE_MS` | `200` | Delay before the first retry, in milliseconds; it doubles for each retry after that |
| `AETELIER_MCP_RETRY_MAX_MS` | `2000` | Longest backoff between two attempts, in milliseconds |
| `AETELIER_MCP_RETRY_AFTER_MAX_MS` | `10000` | Longest `Retry-After` a read waits out before it retries, in milliseconds |

A read (`GET`) is retried after a connection failure, a timeout or another request error,
and on HTTP 5xx or 429. A retry waits at least the `Retry-After` the answer carries; when
that is longer than `AETELIER_MCP_RETRY_AFTER_MAX_MS`, the read is not retried and its
refusal returns at once with `retry_after`. A write (`deploy_collector`, `collector_command`,
`stop_collector`, `fit_hawkes`, `forecast_fit`, `clarion_request`, `signals_create`,
`signals_pause`, `signals_resume`, `signals_stop`) is retried only when the connection failed, never after a timeout, a 429
or a 5xx, so a write that may have reached the service is not sent twice.

## Build

```
cargo build --release
```

Produces `target/release/aetelier-mcp` (server) and
`target/release/aetelier-mcp-agent` (agent).

## Install from a release

Each release publishes `aetelier-mcp` tarballs for `aarch64-apple-darwin`,
`x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`, and a `SHA256SUMS` file
that lists them. Each tarball holds the binary, `LICENSE` and `README.md`.

```bash
tag="$(gh release view -R aetelierxyz/aetelier-mcp --json tagName -q .tagName)"
target=aarch64-apple-darwin
gh release download "$tag" -R aetelierxyz/aetelier-mcp -p "aetelier-mcp-$tag-$target.tar.gz" -p SHA256SUMS
shasum -a 256 -c SHA256SUMS --ignore-missing
tar -xzf "aetelier-mcp-$tag-$target.tar.gz"
mkdir -p ~/.local/bin
install -m 0755 "aetelier-mcp-$tag-$target/aetelier-mcp" ~/.local/bin/
```

## Verify

Every tarball and the binary inside it carry a GitHub build provenance attestation from
the release workflow:

```bash
gh attestation verify "aetelier-mcp-$tag-$target.tar.gz" -R aetelierxyz/aetelier-mcp --signer-workflow aetelierxyz/aetelier-mcp/.github/workflows/release.yml --source-ref "refs/tags/$tag"
gh attestation verify "aetelier-mcp-$tag-$target/aetelier-mcp" -R aetelierxyz/aetelier-mcp --signer-workflow aetelierxyz/aetelier-mcp/.github/workflows/release.yml --source-ref "refs/tags/$tag"
gh release verify "$tag" -R aetelierxyz/aetelier-mcp
```

Release tags are SSH-signed. Check one against the signers listed in
`.github/allowed_signers`:

```bash
git clone https://github.com/aetelierxyz/aetelier-mcp
cd aetelier-mcp
git -c gpg.ssh.allowedSignersFile=.github/allowed_signers tag -v "$tag"
```

The release workflow publishes only from a signed annotated tag that is on `main` and
equals `v` plus the workspace version, and only after the tests pass.

## Connect a client

Over stdio the client launches the binary with the key in its environment. Over
HTTP it sends the key as a bearer to the hosted endpoint. `.mcp.json.example`
holds both entries:

```json
{
  "mcpServers": {
    "aetelier": {
      "command": "/absolute/path/to/aetelier-mcp",
      "env": { "AETELIER_API_KEY": "<your-api-key>" }
    },
    "aetelier-hosted": {
      "type": "http",
      "url": "https://aetelier.xyz/mcp",
      "headers": { "Authorization": "Bearer <your-api-key>" }
    }
  }
}
```

## Serve over HTTP

```
aetelier-mcp serve --listen 0.0.0.0:8330
```

Serves MCP Streamable HTTP at `/mcp` (stateless, each response streamed as SSE
with a keep-alive every 15 s, so long fits outlast proxy idle timeouts) and
liveness at `/healthz`. Every `/mcp` request needs `Authorization: Bearer <API key>`, answered
with `401` and `WWW-Authenticate: Bearer` when it is missing. The server forwards
each caller's key to the platform and holds none of its own; `buy_units` and
`topup_pricing` send no key at all. Requests whose `Host` is not in `AETELIER_MCP_ALLOWED_HOSTS` are refused. Over HTTP,
`clarion_download` writes nothing and returns file URLs, fetch commands and verify
commands instead. The `Dockerfile` builds this mode.

## Run the agent

The agent spawns the server, performs the MCP handshake, runs a task, and prints
an engagement report.

```
./scripts/demo.sh
```

With `AETELIER_MCP_LLM_URL` set, the agent runs an LLM tool-use loop against that
endpoint, with the model, header names and key variable taken from the settings
below. Otherwise it runs a deterministic prompt-driven policy that takes every
decision from a tool result. Pass a custom task with `--task "<prompt>"`.

Both paths exercise the same engagement: check health, pick the best-colocated
exchange, register a remote BTC collector, audit governance on an established
stream, fit a Hawkes model to a trades dataset (adapting the tolerance until it
converges), forecast from the fit, and stop the collector. A refusal with a `category`, an
HTTP 402 or 429, or a `retry_after` is not retried with another tolerance: it ends the fit or
deploy step, and the report names its code, the shortfall and the bundle that covers it. The
deterministic policy first waits out a `retry_after` of 30 s or less and calls the tool once
more, unless the refusal is an HTTP 402 or its category is `units` or `access`; the step then
ends only if the second answer is such a refusal too.

A fit charges compute tokens against your account balance.

Before the task, the agent calls `platform_health` and stops when overseer, the API key,
overdex, overwatch or overplex is not `ok`.

| Variable | Default | Meaning |
| --- | --- | --- |
| `AETELIER_MCP_TASK` | the engagement above | Task the agent runs; `--task "<prompt>"` overrides it |
| `AETELIER_MCP_SERVER_BIN` | `aetelier-mcp` next to the agent binary, else from `PATH` | Server binary the agent launches; `--server-bin <path>` overrides it |
| `AETELIER_MCP_SKIP_HEALTH_GATE` | unset | Set to any value to run the task even when `platform_health` reports a service that is not `ok` |

### LLM endpoint

Each turn is a `POST` to `AETELIER_MCP_LLM_URL` with the API key in the header that
`AETELIER_MCP_LLM_AUTH_HEADER` names and a JSON body of `model`, `max_tokens`, `system`,
`tools` (each `name`, `description` and `input_schema`) and `messages`. The endpoint
answers with `content` blocks of type `text` or `tool_use` (`id`, `name`, `input`), a
`stop_reason` that stays `tool_use` while the model calls tools, and `usage` token
counts; tool results go back as `tool_result` blocks. The URL must be `https`, or `http`
on a loopback host such as `localhost`, `127.0.0.1` or `[::1]`, and redirects are not
followed, so the key reaches only that URL. These settings have no defaults: with
`AETELIER_MCP_LLM_URL` set, the agent stops before launching the server when the URL,
the model, the header name or the key variable is missing or invalid, the named key
variable is empty, or only one of the two version settings is set.

| Variable | Default | Meaning |
| --- | --- | --- |
| `AETELIER_MCP_LLM_URL` | none | Endpoint of the tool-use loop, `https` or loopback `http`; unset runs the deterministic policy |
| `AETELIER_MCP_LLM_MODEL` | none | Model named in every request |
| `AETELIER_MCP_LLM_AUTH_HEADER` | none | Name of the header that carries the API key |
| `AETELIER_MCP_LLM_API_KEY_VAR` | none | Name of the environment variable that holds the API key |
| `AETELIER_MCP_LLM_VERSION_HEADER`, `AETELIER_MCP_LLM_VERSION` | none | Optional version header name and value, set together |

### Cost controls (LLM mode)

The LLM path enforces a hard USD budget: it tracks spend from each response's token
usage at the configured rates and stops before the next request once the estimate
reaches the budget.

| Variable | Default | Meaning |
| --- | --- | --- |
| `AETELIER_MCP_USD_BUDGET` | `1.00` | Hard spend ceiling for one run (USD) |
| `AETELIER_MCP_MAX_TOKENS` | `1024` | Per-response output cap |
| `AETELIER_MCP_MAX_TURNS` | `14` | Tool-use turn cap |
| `AETELIER_MCP_PRICE_IN` / `AETELIER_MCP_PRICE_OUT` | `1.0` / `5.0` | USD per million input / output tokens; set the model's rates |

Set a spend limit with the model provider as the outer backstop; these in-agent
limits keep a single run bounded.

### Sample report

```
AETELIER MCP — ENGAGEMENT REPORT
================================
health      : overseer=ok api_key=ok overdex=ok overwatch=ok overplex=ok
colocation  : best=binance score=0.963; 21 exchanges ranked
deploy      : deployed binance BTCUSDT (service=00000000, binding=11111111) status=deploying
governance  : 4 streams; coinbase BTC/USDT orderbook completeness=critical (4.9%), quality max_severity=none
fit         : kraken · ETH-USD · trades: converged=true, branching_ratio=0.182, n_train=561 -> self-exciting (rejects Poisson)  [tolerance used: 10000]
forecast    : 10-step forecast; final cumulative gap ~48183ms
cleanup     : collector stop requested
```

## Test

```
cargo test
```
