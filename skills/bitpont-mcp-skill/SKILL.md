---
name: bitpont-mcp-skill
description: Get read-only SOL swap and USDC bridge quotes or split a USDC payout by weight using Bitpont MCP through UXC.
---

# Bitpont MCP

Use this skill when someone asks for a Bitpont estimate or payout breakdown.
It needs UXC and access to the [hosted server](https://www.bitpont.com/help/ai-agents/connect-bitpont-mcp/).
The three previews below work without a wallet, account or API key. LiMiT operates
Bitpont. [Fees](https://www.bitpont.com/fees/) can apply to swaps and bridges.

## Connect

1. Probe `uxc https://www.bitpont.com/api/v1/mcp -h`. Confirm `ok` and
   `protocol == "mcp"` before using the endpoint.
2. Check `command -v bitpont-mcp-cli`. If missing, run
   `uxc link bitpont-mcp-cli https://www.bitpont.com/api/v1/mcp`.
   Confirm that `bitpont-mcp-cli -h` shows the same endpoint. Leave an
   unrelated link untouched. The direct invocation
   `uxc https://www.bitpont.com/api/v1/mcp <operation> ...` is equivalent to
   `bitpont-mcp-cli <operation> ...`.
3. Inspect the gateway with `bitpont-mcp-cli bitpont_callTool -h`.
   If authentication is required, stop and report that public access has
   changed. Never ask for a seed phrase, private key or signing permission.

## Preview

Use only these three tools through the gateway. The gateway also exposes
write operations. Never follow a suggested next step to prepare, approve,
sign, send or resume a transaction.

| Request | Tool | Input amount |
| --- | --- | --- |
| SOL to USDC on Solana | `bitpont_solQuote` | Lamports as a string |
| Native USDC from Base to Solana | `bitpont_bridgeQuote` | Millionths of a USDC as a string |
| Divide USDC by integer weights | `bitpont_treasuryWeightedPayout` | Decimal USDC string, up to six places |

For each request, substitute the selected name in both checks below.

```bash
bitpont-mcp-cli bitpont_getToolPermissions name=bitpont_solQuote
bitpont-mcp-cli bitpont_getToolSchema name=bitpont_solQuote
```

Require `access == "read-only"`, `publicAccess == true` and `walletRequired == false`.
Use the [tested payloads](references/usage-patterns.md) with the requested
amount and slippage. Ask about ambiguous units or networks. Use integer
arithmetic and reject excess precision. Keep wallets, recipient addresses,
invoice details and personal names out of the request.

## Read the result

Check `ok`, `kind == "call_result"`, `protocol == "mcp"` and no
`data.isError`. Read `data.structuredContent` when present, otherwise parse
the JSON in the text content block. Stop on errors or malformed results.

For a preview require `state == "available"`. Show warnings, fees and the
minimum separately from expected output. Give the relevant review link only
for a matching market. The link opens a fresh form. The user must check the
amount, destination and current terms in Bitpont before making a decision.
