---
name: nanswap-openapi-skill
description: Price swaps into and out of Nano (XNO) with the public Nanswap API through UXC (supported tickers, estimates, limits), for example to pay an XNO price from a stablecoin, with a curated read-only OpenAPI schema and no key.
---

# Nanswap Quote Skill

Use this skill to run read-only Nanswap quote calls through `uxc` + OpenAPI. The usual job is answering "how much USDC (or BTC, SOL, ...) does it take to pay this many XNO", or the reverse.

Reuse the `uxc` skill for shared execution, auth, and error-handling guidance. For Nano account reads, use `nano-rpc-openapi-skill`; to watch a Nano payment arrive, use `nano-websocket-skill`.

## Prerequisites

- `uxc` is installed and available in `PATH`.
- Network access to `https://api.nanswap.com` (public; these reads need no key).
- Access to the curated OpenAPI schema URL:
  - `https://raw.githubusercontent.com/holon-run/uxc/main/skills/nanswap-openapi-skill/references/nanswap-public.openapi.json`

## Scope

This skill covers:

- the list of swappable currencies and their exact tickers: `get:/v1/all-currencies`
- an estimate for a given input amount: `get:/v1/get-estimate`
- the minimum and maximum input for a pair: `get:/v1/get-limits`

This skill does **not** cover:

- creating, funding or tracking a swap order (that needs a Nanswap API key and moves funds)
- sending or receiving Nano, or any key or seed handling

## Core Workflow

1. Use the fixed link command by default:
   - `command -v nanswap-openapi-cli`
   - If missing, create it:
     `uxc link nanswap-openapi-cli https://api.nanswap.com --schema-url https://raw.githubusercontent.com/holon-run/uxc/main/skills/nanswap-openapi-skill/references/nanswap-public.openapi.json`
   - `nanswap-openapi-cli -h`

2. Inspect the operation schema first:
   - `nanswap-openapi-cli get:/v1/get-estimate -h`

3. Find the exact tickers, then quote:
   - `nanswap-openapi-cli get:/v1/all-currencies`
   - `nanswap-openapi-cli get:/v1/get-limits from=USDC-BASE to=XNO`
   - `nanswap-openapi-cli get:/v1/get-estimate from=USDC-BASE to=XNO amount=10`
   - `nanswap-openapi-cli get:/v1/get-estimate from=XNO to=USDC-BASE amount=5`

## Operations

- `get:/v1/all-currencies`
- `get:/v1/get-estimate`
- `get:/v1/get-limits`

## Paying an XNO Price From Another Asset

To learn what a buyer holding USDC on Base needs in order to pay `P` XNO:

1. `get:/v1/get-estimate from=USDC-BASE to=XNO amount=<guess>` gives `amountTo` for a trial amount; scale the guess by `P / amountTo` and quote again to confirm.
2. Check the input against `get:/v1/get-limits from=USDC-BASE to=XNO`.
3. Leave margin: an estimate is not a firm price, and the final amount is set when an order is created.

## Guardrails

- Keep automation on the JSON output envelope; do not use `--text`.
- `get:/v1/all-currencies` is large (about 240 KB, over 1,300 tickers). UXC then returns a preview in `data` with `meta.artifact_truncated: true` and writes the full body to `meta.artifact_path`; read that file for the complete list, for example `jq '."USDC-BASE"' <artifact_path>`.
- Use the object keys of `get:/v1/all-currencies` as tickers, not the inner `ticker` field (the entry `USDC-BASE` has `"ticker":"usdc"`). Stablecoins carry their network after a dash (`USDC-BASE`, `USDC-SOL`, `USDT-TRX`); a bare `USDC` is refused.
- Errors can arrive with HTTP 200, for example `{"error":true,"message":"tickers not valid"}`. Check `data.error` before reading `amountTo`, `min` or `max`.
- Amounts here are whole units (XNO, not raw). Convert to raw only when building a Nano payment: 1 XNO = 10^30 raw.
- Treat this skill as read-only. It never creates an order, and it never needs or sends an API key.

## References

- Usage patterns: `references/usage-patterns.md`
- Curated OpenAPI schema: `references/nanswap-public.openapi.json`
