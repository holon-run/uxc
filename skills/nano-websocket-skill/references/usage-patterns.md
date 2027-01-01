# Usage Patterns

## Watch one account for incoming payments

```bash
uxc source ensure nano payments:shop wss://nanoslo.0x.no/websocket \
  --transport websocket \
  --init-frame '{"action":"subscribe","topic":"confirmation","ack":true,"options":{"accounts":["nano_3t6k35gi95xu6tergt6p69ck76ogmitsa8mnijtpxm9fkcm736xtoncuohr3"]}}'
```

## Watch several accounts in one source

```bash
uxc source ensure nano payments:all wss://nanoslo.0x.no/websocket \
  --transport websocket \
  --init-frame '{"action":"subscribe","topic":"confirmation","ack":true,"options":{"accounts":["nano_<first>","nano_<second>"]}}'
```

## Use the second public node

```bash
uxc source ensure nano payments:shop-rainstorm wss://rainstorm.city/websocket \
  --transport websocket \
  --init-frame '{"action":"subscribe","topic":"confirmation","ack":true,"options":{"accounts":["nano_3t6k35gi95xu6tergt6p69ck76ogmitsa8mnijtpxm9fkcm736xtoncuohr3"]}}'
```

## Check the source and read events

```bash
uxc source status nano payments:shop
uxc stream read <stream_id> --limit 50
uxc stream read <stream_id> --after-offset 10 --limit 50
```

## Pick out payments to the watched account

Each event carries the node's message under `raw_payload`. A payment to the watched account has:

- `raw_payload.message.block.subtype` = `send`
- `raw_payload.message.block.link_as_account` = the watched account
- `raw_payload.message.amount` = amount in raw (1 XNO = 10^30 raw)

## Stop

```bash
uxc source stop nano payments:shop
```

## Equivalent one-off reads

For a balance or the blocks still waiting to be received, use `nano-rpc-openapi-skill`:

```bash
nano-rpc-openapi-cli post:/proxy '{"action":"receivable","account":"nano_3t6k35gi95xu6tergt6p69ck76ogmitsa8mnijtpxm9fkcm736xtoncuohr3","count":"5","source":"true"}'
```
