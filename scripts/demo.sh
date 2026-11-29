#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

echo "[demo] building release binaries"
cargo build --release

echo "[demo] platform: ${AETELIER_URL:-https://aetelier.xyz}"
if [ -z "${AETELIER_API_KEY:-}" ]; then
  echo "[demo] AETELIER_API_KEY is not set: create a key in the webapp under Settings -> Security" >&2
  exit 1
fi

echo "[demo] fits charge compute tokens against your account balance."
echo "       If a fit returns 'payment required', top up in the webapp under"
echo "       Settings -> Tokens (or ask your platform operator), then re-run."

if [ -n "${AETELIER_MCP_LLM_URL:-}" ]; then
  echo "[demo] mode: LLM (${AETELIER_MCP_LLM_MODEL:-AETELIER_MCP_LLM_MODEL is not set})"
else
  echo "[demo] mode: deterministic policy (set AETELIER_MCP_LLM_URL and the other AETELIER_MCP_LLM_* settings to drive with a model)"
fi

exec ./target/release/aetelier-mcp-agent "$@"
