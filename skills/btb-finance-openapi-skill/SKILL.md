---
name: btb-finance-openapi-skill
description: Operate BTB Finance DeFi data APIs through UXC with a curated OpenAPI schema, free tier or API key auth, and read-first guardrails.
---

# BTB Finance API Skill

Use this skill to run BTB Finance DeFi data operations through `uxc` + OpenAPI.

Reuse the `uxc` skill for shared execution, auth, and error-handling guidance.

## Prerequisites

- `uxc` is installed and available in `PATH`.
- Network access to `https://mcp.btb.finance`.
- Access to the curated OpenAPI schema URL:
  - `https://raw.githubusercontent.com/holon-run/uxc/main/skills/btb-finance-openapi-skill/references/btb-finance.openapi.json`

## Scope

This skill covers a read-only DeFi data surface on `mcp.btb.finance`:

- yield comparison across lending, vaults, staking and RWA for one token
- liquidity pool discovery with a risk grade (A best to E worst), search and per-pool details
- token risk check (honeypot flag, buy and sell tax) and world USD prices
- live on-chain DEX pool prices with the pool used and its TVL
- stablecoin, LST and LRT depeg scan
- DeFi protocol positions for a wallet across chains
- tokenized stocks grouped by security, issuer and network

This skill does **not** cover:

- transaction builders (swaps, LP, borrow) that return sign links
- paid x402 routes under `/api/x402/`
- the full BTB surface (see `https://mcp.btb.finance/openapi.json`) or the MCP endpoint at `https://mcp.btb.finance/mcp`

## Authentication

No key is needed for the free tier (20 calls a minute). Optional options for more volume:

- API key sent in the `x-api-key` header (accounts at `https://mcp.btb.finance/developers`)
- x402 pay per call routes (not wrapped by this skill)

Never put a key in prompts, examples or committed files.

## Core Workflow

1. Use the fixed link command by default:
   - `command -v btb-finance-openapi-cli`
   - If missing, create it:
     `uxc link btb-finance-openapi-cli https://mcp.btb.finance --schema-url https://raw.githubusercontent.com/holon-run/uxc/main/skills/btb-finance-openapi-skill/references/btb-finance.openapi.json`
   - `btb-finance-openapi-cli -h`

2. Inspect operation schema first:
   - `btb-finance-openapi-cli get:/api/v1/yield/compare -h`
   - `btb-finance-openapi-cli get:/api/v1/pool/top -h`

3. Prefer narrow read validation before broader reads:
   - `btb-finance-openapi-cli get:/api/v1/token/price symbol=ETH`
   - `btb-finance-openapi-cli get:/api/v1/yield/compare token=USDC limit=3`

## Operations

- `get:/api/v1/yield/compare`
- `get:/api/v1/pool/top`
- `get:/api/v1/pool/search`
- `get:/api/v1/pool/details`
- `get:/api/v1/token/quick_check`
- `get:/api/v1/token/price`
- `get:/api/v1/token/onchain_price`
- `get:/api/v1/scan/depeg`
- `get:/api/v1/wallet/portfolio`
- `get:/api/v1/stocks/tokenized_stocks`

## Guardrails

- Keep automation on the JSON output envelope; do not use `--text`.
- Parse stable fields first: `ok`, `kind`, `protocol`, `data`, `error`.
- Treat this v1 skill as read-only.
- Stay under 20 calls a minute on the free tier; a 429 means wait and retry.
- Pool risk grades and token checks are data, not financial advice.
- `btb-finance-openapi-cli <operation> ...` is equivalent to `uxc https://mcp.btb.finance --schema-url <btb_finance_openapi_schema> <operation> ...`.

## References

- Usage patterns: `references/usage-patterns.md`
- Curated OpenAPI schema: `references/btb-finance.openapi.json`
- BTB Finance developer docs: https://mcp.btb.finance/developers
