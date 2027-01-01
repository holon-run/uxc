# Usage Patterns

These reads do not require auth.

## Link once

```bash
uxc link nanswap-openapi-cli https://api.nanswap.com \
  --schema-url https://raw.githubusercontent.com/holon-run/uxc/main/skills/nanswap-openapi-skill/references/nanswap-public.openapi.json
```

## Find exact tickers

```bash
nanswap-openapi-cli get:/v1/all-currencies
```

Stablecoins are listed per network, for example `USDC-BASE`, `USDC-SOL`, `USDT-TRX`.

The answer is large, so `data` is a preview. The full list is in the file named by `meta.artifact_path`:

```bash
jq '."USDC-BASE", .XNO' <artifact_path>
```

## Limits for a pair

```bash
nanswap-openapi-cli get:/v1/get-limits from=USDC-BASE to=XNO
```

## Estimate a stablecoin into Nano (XNO)

```bash
nanswap-openapi-cli get:/v1/get-estimate from=USDC-BASE to=XNO amount=10
```

## Estimate Nano (XNO) into a stablecoin

```bash
nanswap-openapi-cli get:/v1/get-estimate from=XNO to=USDC-BASE amount=5
```

## Other assets

```bash
nanswap-openapi-cli get:/v1/get-estimate from=BTC to=XNO amount=0.001
nanswap-openapi-cli get:/v1/get-limits from=BTC to=XNO
```

## Equivalent direct call

```bash
uxc https://api.nanswap.com --schema-url <nanswap_openapi_schema> get:/v1/get-estimate from=USDC-BASE to=XNO amount=10
```
