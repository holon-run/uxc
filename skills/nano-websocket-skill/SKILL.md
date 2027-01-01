---
name: nano-websocket-skill
description: Watch Nano (XNO) block confirmations for chosen accounts through UXC raw WebSocket sources, to detect incoming payments as they confirm, with raw-unit and account-filter guardrails.
---

# Nano WebSocket Skill

Use this skill to follow confirmed Nano (XNO) blocks live, through a managed `uxc source` on a Nano node's WebSocket. The usual job is watching an account for incoming payments.

Reuse the `uxc` skill for generic runtime behavior and the JSON envelope. For one-off reads (balance, history, receivable blocks), use `nano-rpc-openapi-skill`.

## Prerequisites

- `uxc` is installed and available in `PATH`.
- Network access to a Nano node WebSocket:
  - `wss://nanoslo.0x.no/websocket` (public, keyless, the default here)
  - `wss://rainstorm.city/websocket` (public, keyless; it only accepts subscriptions that name accounts)
  - or your own node's WebSocket (`ws://127.0.0.1:7078` on a default node)

## Scope

This skill covers:

- the `confirmation` topic, filtered to the accounts you name
- detecting incoming payments to an account, and outgoing sends from it
- reading the confirmed blocks back from the managed stream

This skill does **not** cover:

- sending, receiving or signing blocks, or any key handling
- RPC reads (use `nano-rpc-openapi-skill`)
- other WebSocket topics (votes, telemetry, active difficulty)

## Endpoint Model

- The node WebSocket takes a JSON subscribe message after it connects. It is passed with `--init-frame`.
- With `"ack":true` the first event is `{"ack":"subscribe",...}`. Each later event has `topic: "confirmation"` and a `message` with:
  - `account`: the account that made the block
  - `amount`: the amount moved, in raw (1 XNO = 10^30 raw)
  - `hash`: the block hash
  - `confirmation_type`: for example `active_quorum`
  - `block`: the full block, with `subtype` (`send`, `receive`, `change`, ...) and `link_as_account`
- With `"options":{"accounts":[...]}` the node sends only confirmations that involve those accounts. That includes a send *to* a listed account from anyone else, so the filter is what makes payment watching work.

## Core Workflow

1. Start a managed source for the account to watch:
   - `uxc source ensure nano payments:shop wss://nanoslo.0x.no/websocket --transport websocket --init-frame '{"action":"subscribe","topic":"confirmation","ack":true,"options":{"accounts":["nano_3t6k35gi95xu6tergt6p69ck76ogmitsa8mnijtpxm9fkcm736xtoncuohr3"]}}'`
2. Check that it runs and find its stream:
   - `uxc source status nano payments:shop` (see `status`, `last_error` and `stream_id`)
3. Read the confirmed blocks:
   - `uxc stream read <stream_id> --limit 50`
   - `uxc stream read <stream_id> --after-offset <last_offset_seen> --limit 50`
4. Stop the source when finished:
   - `uxc source stop nano payments:shop`

## Recognizing a Payment

A payment **to** account `A` is an event where:

- `raw_payload.topic` is `confirmation`
- `raw_payload.message.block.subtype` is `send`
- `raw_payload.message.block.link_as_account` is `A`
- `raw_payload.message.amount` is the amount paid, in raw

The funds are then receivable by `A`. They count in `A`'s balance only after `A` publishes a `receive` block, which shows up in the same stream as `subtype: "receive"` with `account: A`.

Compare amounts as integers of raw, never as floats: 0.1 XNO is `100000000000000000000000000000`.

## Runtime Validation

The following flows were validated live with `uxc` 0.27.0 on 2027-01-01:

- `wss://nanoslo.0x.no/websocket`, no filter: an `ack` event, then about 14 confirmations in 40 seconds, each with `message.account`, `message.amount`, `message.hash`, `message.confirmation_type` and `message.block`
- `wss://nanoslo.0x.no/websocket` and `wss://rainstorm.city/websocket`, filtered to one busy account: both delivered the same 12 confirmations in 45 seconds and nothing for other accounts
- filtered to an account that was being paid: the stream carried the sender's `send` block with `link_as_account` equal to the watched account, and the watched account's `receive` blocks
- `wss://rainstorm.city/websocket` without `accounts`: refused with `Subscribe to ALL not allowed. Please include an array of accounts.`

## Guardrails

- Keep automation on the JSON output envelope; do not use `--text`.
- Always name the accounts in `options.accounts`. An unfiltered stream carries every confirmation on the network, and some public nodes refuse it.
- The stream starts empty: it holds only what confirmed after the source started. After a gap, catch up with `nano-rpc-openapi-skill` (`receivable`, `account_history`) before trusting the stream again.
- Amounts are raw strings. Convert with 1 XNO = 10^30 raw, using integer arithmetic.
- Treat an order as paid only from a `send` whose `link_as_account` is your account, never from the sender's word.
- This skill is read-only. It does not publish receive blocks or sign anything.
- `uxc source ensure` is the entry point. The older `uxc subscribe start` surface no longer exists in current `uxc`.

## References

- Usage patterns:
  - `references/usage-patterns.md`
- Nano WebSocket documentation:
  - https://docs.nano.org/integration-guides/websockets/
