# BTB Finance API Skill - Usage Patterns

## Link Setup

```bash
command -v btb-finance-openapi-cli
uxc link btb-finance-openapi-cli https://mcp.btb.finance \
  --schema-url https://raw.githubusercontent.com/holon-run/uxc/main/skills/btb-finance-openapi-skill/references/btb-finance.openapi.json
btb-finance-openapi-cli -h
```

The free tier does not require auth (20 calls a minute). For more volume, send an API key in the `x-api-key` header; see https://mcp.btb.finance/developers. Do not commit keys.

## Read Examples

```bash
# Compare lending, vault, staking and RWA yields for a token
btb-finance-openapi-cli get:/api/v1/yield/compare token=USDC limit=3

# Top pools on a chain by TVL, each with a risk grade
btb-finance-openapi-cli get:/api/v1/pool/top chain=base sortBy=tvl limit=3

# Find every pool for a pair, then read one in full
btb-finance-openapi-cli get:/api/v1/pool/search query=SOL-USDC chain=solana limit=3
btb-finance-openapi-cli get:/api/v1/pool/details pool=solana:Czfq3xZZDmsdGdUyrNLtRhGc47cXcZtLG4crryfu44zE

# Token risk check and prices
btb-finance-openapi-cli get:/api/v1/token/quick_check chain=ethereum token=0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48
btb-finance-openapi-cli get:/api/v1/token/price symbol=ETH
btb-finance-openapi-cli get:/api/v1/token/onchain_price chain=base token=WETH limit=1

# Pegged assets trading away from target
btb-finance-openapi-cli get:/api/v1/scan/depeg

# DeFi positions for a wallet
btb-finance-openapi-cli get:/api/v1/wallet/portfolio wallet=0xd8dA6BF26964aF9A7eEd9fe7f5Ffa45F34D51E14

# Tokenized stocks
btb-finance-openapi-cli get:/api/v1/stocks/tokenized_stocks query=TSLA limit=2
```

## Fallback Equivalence

- `btb-finance-openapi-cli <operation> ...` is equivalent to
  `uxc https://mcp.btb.finance --schema-url <btb_finance_openapi_schema> <operation> ...`.
