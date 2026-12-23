# Nano Node RPC Skill - Usage Patterns

## Link Setup

```bash
command -v nano-rpc-openapi-cli
uxc link nano-rpc-openapi-cli https://node.somenano.com \
  --schema-url https://raw.githubusercontent.com/holon-run/uxc/main/skills/nano-rpc-openapi-skill/references/nano-rpc-read.openapi.json
nano-rpc-openapi-cli -h
nano-rpc-openapi-cli post:/proxy -h
```

## Read Examples

```bash
# Ledger block count and cemented (confirmed) count
nano-rpc-openapi-cli post:/proxy '{"action":"block_count"}'

# Node vendor, protocol version and network
nano-rpc-openapi-cli post:/proxy '{"action":"version"}'

# Balance and receivable amount of an account, in raw
nano-rpc-openapi-cli post:/proxy '{"action":"account_balance","account":"nano_3t6k35gi95xu6tergt6p69ck76ogmitsa8mnijtpxm9fkcm736xtoncuohr3"}'

# Frontier, block count and representative
nano-rpc-openapi-cli post:/proxy '{"action":"account_info","account":"nano_3t6k35gi95xu6tergt6p69ck76ogmitsa8mnijtpxm9fkcm736xtoncuohr3","representative":"true"}'

# Five most recent blocks of an account
nano-rpc-openapi-cli post:/proxy '{"action":"account_history","account":"nano_3t6k35gi95xu6tergt6p69ck76ogmitsa8mnijtpxm9fkcm736xtoncuohr3","count":"5"}'

# Blocks sent to the account and not received yet, with sender and amount
nano-rpc-openapi-cli post:/proxy '{"action":"receivable","account":"nano_3t6k35gi95xu6tergt6p69ck76ogmitsa8mnijtpxm9fkcm736xtoncuohr3","count":"5","source":"true"}'

# One block by hash, contents as JSON
nano-rpc-openapi-cli post:/proxy '{"action":"block_info","hash":"ECCB8CB65CD3106EDA8CE9AA893FEAD497A91BCA903890CBD7A5C59F06AB9113","json_block":"true"}'

# Public key behind an address
nano-rpc-openapi-cli post:/proxy '{"action":"account_key","account":"nano_3t6k35gi95xu6tergt6p69ck76ogmitsa8mnijtpxm9fkcm736xtoncuohr3"}'
```

## Paging Account History

`account_history` returns a `previous` hash when older blocks exist. Pass it as `head` to continue:

```bash
nano-rpc-openapi-cli post:/proxy '{"action":"account_history","account":"nano_3t6k35gi95xu6tergt6p69ck76ogmitsa8mnijtpxm9fkcm736xtoncuohr3","count":"5","head":"<previous hash>"}'
```

## Units

Amounts are strings in raw. 1 XNO = 10^30 raw, so divide by `1000000000000000000000000000000` with integer or decimal arithmetic.

## Fallback Equivalence

- `nano-rpc-openapi-cli <operation> ...` is equivalent to
  `uxc https://node.somenano.com --schema-url <nano_rpc_openapi_schema> <operation> ...`.
