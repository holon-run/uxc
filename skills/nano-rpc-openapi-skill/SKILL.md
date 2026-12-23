---
name: nano-rpc-openapi-skill
description: Operate Nano (XNO) node RPC reads (balances, account history, receivable blocks, block lookups) through UXC with a curated OpenAPI schema, a keyless public node, and read-only guardrails.
---

# Nano Node RPC Skill

Use this skill to run read-only Nano (XNO) ledger queries through `uxc` + OpenAPI.

Reuse the `uxc` skill for shared execution, auth, and error-handling guidance.

## Prerequisites

- `uxc` is installed and available in `PATH`.
- Network access to `https://node.somenano.com/proxy` (public, keyless) or another Nano node RPC endpoint.
- Access to the curated OpenAPI schema URL:
  - `https://raw.githubusercontent.com/holon-run/uxc/main/skills/nano-rpc-openapi-skill/references/nano-rpc-read.openapi.json`

## Scope

This skill covers a read-only subset of the Nano node RPC:

- ledger and node status: `block_count`, `version`
- account reads: `account_balance`, `account_info`, `account_history`, `account_representative`, `account_key`
- incoming funds not yet received: `receivable`
- one block by hash: `block_info`

This skill does **not** cover:

- `send`, `receive`, `process`, `work_generate` or any `wallet_*` action
- key or seed handling of any kind
- websocket confirmation subscriptions

## Authentication

The SomeNano public proxy needs no key. It answers with `requestsLimit` / `requestsRemaining` fields and refuses actions outside its allow list (for example `{"error":"Action send not allowed"}`).

## Core Workflow

1. Use the fixed link command by default:
   - `command -v nano-rpc-openapi-cli`
   - If missing, create it:
     `uxc link nano-rpc-openapi-cli https://node.somenano.com --schema-url https://raw.githubusercontent.com/holon-run/uxc/main/skills/nano-rpc-openapi-skill/references/nano-rpc-read.openapi.json`
   - `nano-rpc-openapi-cli -h`

2. Inspect the operation schema first:
   - `nano-rpc-openapi-cli post:/proxy -h`

3. The Nano RPC is one POST endpoint; the `action` field selects the call. Pass the body as bare JSON:
   - `nano-rpc-openapi-cli post:/proxy '{"action":"block_count"}'`
   - `nano-rpc-openapi-cli post:/proxy '{"action":"account_balance","account":"nano_3t6k35gi95xu6tergt6p69ck76ogmitsa8mnijtpxm9fkcm736xtoncuohr3"}'`
   - `nano-rpc-openapi-cli post:/proxy '{"action":"account_history","account":"nano_3t6k35gi95xu6tergt6p69ck76ogmitsa8mnijtpxm9fkcm736xtoncuohr3","count":"5"}'`
   - `nano-rpc-openapi-cli post:/proxy '{"action":"receivable","account":"nano_3t6k35gi95xu6tergt6p69ck76ogmitsa8mnijtpxm9fkcm736xtoncuohr3","count":"5","source":"true"}'`
   - `nano-rpc-openapi-cli post:/proxy '{"action":"block_info","hash":"ECCB8CB65CD3106EDA8CE9AA893FEAD497A91BCA903890CBD7A5C59F06AB9113","json_block":"true"}'`

## Operations

- `post:/proxy` with `action` one of:
  - `block_count`
  - `version`
  - `account_balance`
  - `account_info`
  - `account_history`
  - `receivable`
  - `block_info`
  - `account_key`
  - `account_representative`

## Guardrails

- Keep automation on the JSON output envelope; do not use `--text`.
- Parse stable fields first: `ok`, `kind`, `protocol`, `data`, `error`.
- Treat this v1 skill as read-only. Never send `send`, `receive`, `process` or `wallet_*` actions, and never put a private key or seed in a request.
- Amounts are decimal strings in raw: 1 XNO = 10^30 raw. Convert with integer or decimal arithmetic, never floating point (`325586539664609129644855132177` raw is `0.325586539664609129644855132177` XNO).
- The node returns errors as HTTP 200 with an `error` field in `data` (for example `{"error":"Bad account number"}`, or `{"error":"Account not found"}` from `account_info` for an account that has never been opened). Check `data.error` before reading other fields. A public proxy can also return a transient upstream error such as a node timeout in that field; retry later instead of treating it as an empty account.
- All numeric request parameters (`count`, `threshold`) are strings, as the node expects.
- `nano-rpc-openapi-cli <operation> ...` is equivalent to `uxc https://node.somenano.com --schema-url <nano_rpc_openapi_schema> <operation> ...`. To use your own node, link the same schema against its RPC base URL and use its RPC path.

## References

- Usage patterns: `references/usage-patterns.md`
- Curated OpenAPI schema: `references/nano-rpc-read.openapi.json`
- Nano RPC protocol: https://docs.nano.org/commands/rpc-protocol/
- Block explorer for checking results: https://nanexplorer.com/nano/accounts/nano_3t6k35gi95xu6tergt6p69ck76ogmitsa8mnijtpxm9fkcm736xtoncuohr3
