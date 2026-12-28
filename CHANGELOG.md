# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.27.0] - 2026-12-28

### Fixed
- The embedded MCP client now falls back to the Legacy protocol when a server
  rejects the Modern `server/discover` probe with an HTTP error status in the
  fallback set plus a JSON-RPC error body (e.g. HTTP 400 + JSON-RPC -32600).
  Servers that do not implement protocol version 2026-07-28, such as
  Readwise MCP, now connect instead of failing (#535).

## [0.26.0] - 2026-12-28

### Fixed
- The first `server/discover` probe in the stdio MCP handshake now uses the
  configured connect timeout instead of a fixed one-second cap. A slow-starting
  server is no longer restarted and downgraded to the legacy `initialize` path,
  while an explicit JSON-RPC `Method not found` (-32601) response still falls
  back immediately (#531).

## [0.25.0] - 2026-12-28

### Added
- `uxc_mcp::McpError::stream_rejection_message()` exposes the server-provided
  `error.message` for pre-active `events/stream` rejections. The untrusted text
  stays hidden from `Debug` and `Display` and is not logged; sanitization is
  left to the host (#527).

### Fixed
- Send `Mcp-Param-<name>` headers for `x-mcp-header` event arguments on
  `events/stream` requests and their retries after a 401, matching
  `events/poll` (#528).
- The nano-rpc-openapi-skill validator now compares every action enum with the
  nine read-only Nano (XNO) actions (#525).

## [0.24.0] - 2026-12-23

### Added
- Embed MCP without the CLI using `uxc-mcp`. Rust hosts can pool sessions,
  call tools, and run independent `events/stream` subscriptions on one client.
  Stdio subprocesses can start with a clean environment (#494, #497, #516, #519).
- Use `uxc-client` for feature-gated OpenAPI, GraphQL, and JSON-RPC access
  with optional HTTP origin binding (#501, #505).
- Managed HTTP credentials can refresh once after a 401 response (#503).

### Fixed
- Preserve MCP event metadata, entity and operation keys, and the session ID
  returned by Modern `server/discover` (#482, #513, #521).
- Reject unsafe OpenAPI path parameter segments (#507).

### Changed
- **Breaking (CLI and Rust API):** UXC no longer discovers or invokes gRPC
  services. Use a dedicated gRPC client for those endpoints. Rust callers
  must remove references to `adapters::grpc`, the `GRpc` variants of
  `ProtocolType` and `AdapterEnum`, and the gRPC metadata helpers.
- **Rust API:** `PollEventsResult::cursor` is now `Option<String>`. Missing and
  null checkpoints are `None`; strings (including `""`) are preserved in
  `Some`. Use the returned option directly where callers previously wrapped
  the cursor in `Some`.
- **Rust API:** `McpClient::open_event_stream` returns an `EventStream` read
  through `EventStream::recv`, `latest_cursor`, and `close` without holding the
  client. `EventStreamHandle`, `next_event_message`, `close_event_stream`, and
  the `uxc_mcp::http_transport` types `HttpEventStream` and
  `HttpEventStreamFrame` are removed. `StreamEventsParams` gains the
  `buffer_capacity` field and `with_buffer_capacity`, so struct literals that
  do not list the new field no longer compile. One client can hold any number
  of concurrent `events/stream` subscriptions: each is routed by subscription
  id into its own bounded mailbox, cancels on its own, and reports why it
  ended (#517).

## [0.23.1] - 2026-11-23

This is the first published release in the 0.23 series. The 0.23.0 tag was retained, but its release workflow did not publish artifacts or packages.

### Added
- Rust applications can use `uxc::mcp` in process over stdio or Streamable HTTP to discover capabilities, list and call tools, and read or poll Events without the UXC CLI or daemon. Applications own event scheduling and checkpoints (#471, #476).
- MCP endpoints that advertise the SEP-3415 Events extension expose `events/list` and `events/poll` in the CLI, including opaque cursors and server-reported replay gaps (#472).
- Managed polling sources can opt into bounded page-index pagination and report possible gaps in source status and logs. A failed page leaves the checkpoint unchanged so the next round can retry (#469, #475).

### Fixed
- Build macOS release archives on `macos-15` after retirement of the `macos-14` runner (#479).
- Upgraded the gRPC transport to tonic 0.14 and removed h2 0.3 and its audit exception while preserving `v1alpha` reflection (#438, #474).
- Updated Cargo dependencies to address audit findings (#473).

## [0.22.0] - 2026-09-15

### Added
- Email: `email-provider-poll` sources can now use `method=POST` with a custom `body`, enabling standard POST-only JMAP services; JMAP account IDs are resolved from poll envelopes with a top-level fallback (#467, #468).

## [0.21.1] - 2026-09-11

### Documentation
- Sync reference docs with recent changes: daemon JSON-RPC email methods (`email.send`, `email.reply`, `email.body.read`, `email.attachment.get`), daemon lifecycle notes (orphan self-termination and `UXC_DAEMON_IDLE_TIMEOUT_SECS`), built-in schema mappings for `api.github.com` and `api.telegram.org`, and typed `uxc-daemon-client` email helpers (#466).
- Simplify the Telegram Bot API skill to rely on the built-in schema mapping instead of requiring `--schema-url` (#466).

## [0.21.0] - 2026-09-11

### Added
- Email: unified body reading with lossless inline content and reliable message references, exposed through the daemon JSON-RPC method `email.body` with typed `emailBodyRead` support in `uxc-daemon-client` (#463, #464).

### Fixed
- Daemon: orphaned daemons now self-terminate when their state directory or socket disappears, with an optional idle timeout via `UXC_DAEMON_IDLE_TIMEOUT_SECS` (#459, #462).
- Schema mapping: built-in `api.telegram.org` OpenAPI mapping so Telegram Bot API protocol detection works out of the box (#460, #461).

## [0.20.0] - 2026-09-09

### Added
- Email OAuth: IMAP/SMTP XOAUTH2 support for Microsoft personal accounts, with device-code login, a default first-party client id overridable via `--client-id`, and OAuth SMTP send (#455).
- Email: controllable first-look backfill depth for poll sources (#450).

### Fixed
- Email: actionable error when IMAP basic auth is disabled for Microsoft 365 personal accounts (#454).
- Email: fixed a TLS provider panic in `email-imap-idle` and hardened IMAP IDLE silent-timeout handling (#458).
- Auth: accept password-class fields as a usable basic-auth secret (#452).
- Auth: warn when daemon-managed sources reference env-sourced secrets, with documented daemon resolution boundaries (#453).
- Daemon: bounded managed-source stop/delete and added RPC timeout context (#451).

## [0.19.0] - 2026-09-08

### Added
- Daemon JSON-RPC methods `email.send` and `email.reply` for outbound email, with typed `emailSend`/`emailReply` methods in `uxc-daemon-client` and caller-supplied `message_id` support for outbound idempotency (#443).

## [0.18.0] - 2026-09-08

### Added
- Email support: MIME attachment metadata parsing for IMAP events with RFC 2047/2231 filename decoding (#437).
- Email support: provider-neutral attachment metadata mapping for Gmail, Microsoft Graph, and JMAP sources (#439).
- Email support: `uxc email attachment get` for lazy attachment retrieval with a 25 MiB default size guardrail (#440).
- Email documentation covering email sources and attachments (#441).

## [0.17.0] - 2026-08-08

### Added
- MCP 2026-07-28 dual-era compatibility: protocol negotiation for stdio (#428), modern Streamable HTTP transport (#429), results pagination and cache with MRTR execution controls (#431), subscriptions/listen and daemon integration (#432), OAuth issuer (RFC 9207) hardening and conformance test harness (#433).
- MCP documentation page covering protocol lifecycle, transport modes, and auth flows.

### Fixed
- Aligned Holon CI trigger configuration to match upstream workflow expectations (#430).

## [0.16.0] - 2026-07-15

### Added
- Email support: IMAP IDLE source for real-time email event notifications (#421).
- Email support: SMTP send and reply commands (#422).
- Email support: Provider poll source transport for periodic email checking (#423).

### Fixed
- Invalidated stale ETag in managed source poll to prevent silent event loss during GitHub Events polling (#425).

## [0.15.8] - 2026-06-21

### Fixed
- Added a GraphQL introspection fallback for providers such as GitHub that reject repeated introspection fields in a single query.
- Restart managed-source stream runners after remote disconnects so daemon status and stream delivery recover automatically.
- Cleaned up temporary daemon homes in tests to prevent leftover daemon processes from leaking between runs.

## [0.15.7] - 2026-06-14

### Fixed
- Reconnect Feishu long-connection WebSocket sessions when heartbeat PONG responses time out, so stale connections recover instead of silently stopping event delivery.

## [0.15.6] - 2026-06-06

### Fixed
- Stabilized daemon socket, log, and database paths by keeping UXC-managed runtime state under the UXC data directory instead of XDG runtime or state environment overrides.
- Report `cursor_out_of_range` when managed-source stream reads request an offset beyond the latest available stream offset.
- Refreshed the Feishu OpenAPI schema.

### Performance
- Reduced managed-source poller hot-path overhead.

## [0.15.5] - 2026-05-14

### Changed
- Improved daemon responsiveness under managed-source load by offloading log writes, adding shared-runtime pooling, and staggering managed-source polling startup.

## [0.15.4] - 2026-04-20

### Added
- Added richer managed-source diagnostics through expanded `uxc source status` runtime progress fields plus the new `uxc source doctor` command for checkpoint, stream, and legacy-file health checks.

### Fixed
- Redacted managed-source endpoints returned by `source status` and `source doctor` so daemon diagnostics no longer expose raw endpoint secrets.

## [0.15.3] - 2026-04-19

### Added
- Added request-level `artifact_compaction` control to runtime invoke options, while defaulting `@holon-run/uxc-daemon-client` requests to inline full payloads for programmatic consumers.

### Fixed
- Tightened `@holon-run/uxc-daemon-client` daemon autostart behavior so normal requests no longer shell out to `uxc daemon start` unless the failure is actually socket-related, while still deduplicating concurrent retry-triggered autostarts.
- Fixed MCP HTTP lifecycle handling to send the required `notifications/initialized` acknowledgment from the transport path before follow-up requests.
- Added daemon-backed MCP HTTP regression coverage for initialized-session bootstrap so the default CLI/daemon path stays aligned with the non-daemon transport behavior.

## [0.15.2] - 2026-04-16

### Fixed
- Fixed OpenAPI request-body argument handling so a schema-defined `body` property no longer collides with the raw `body=...` shorthand, including composed schemas and mixed JSON/multipart operations.
- Updated `rustls-webpki` to `0.103.12` so `Security Audit` clears the current repository-wide advisories without blocking unrelated PRs.

## [0.15.1] - 2026-04-14

### Fixed
- Made direct managed-source stream writes atomic with checkpoint updates so poll sources do not advance progress without persisting the corresponding stream rows.
- Tightened managed-source recovery around sink cursors and runtime state updates so GitHub repo event sources do not silently replay or drop recent events after daemon restarts.

## [0.15.0] - 2026-04-13

### Changed
- Removed the legacy `uxc subscribe ...` CLI surface and daemon `subscription.*` RPCs, making managed `source` the only supported durable subscription surface.
- Refactored managed source execution to own runner tasks, checkpoints, sink cursors, and restart behavior directly instead of layering on the removed legacy subscribe runtime.

### Fixed
- Stopped managed source recovery from recreating duplicate hidden legacy subscription jobs, which had been amplifying background polling load and blocking unrelated foreground requests.
- Fixed managed source sink replay behavior so resumed runners continue from the last consumed cursor instead of re-reading the full sink file and duplicating stream rows.

## [0.14.0] - 2026-04-09

### Added
- Added managed source streams in the daemon/runtime surface so long-lived source-backed streaming flows can be created and reused through the daemon and TypeScript client.

### Fixed
- Refined managed source stream handling after review, tightening daemon behavior around the new runtime path.
- Expanded TypeScript daemon-client coverage for managed source flows to lock the new surface down with integration-oriented tests.

## [0.13.3] - 2026-04-08

### Added
- Added GitHub credential import from the `gh` CLI so existing authenticated GitHub users can bootstrap UXC auth with less manual setup.

### Fixed
- Avoid partial writes when importing GitHub credentials from `gh`, so failed imports do not leave half-written auth state behind.
- Pin Node.js and npm versions in the release workflow to restore npm trusted publishing reliability for `@holon-run/uxc-daemon-client`.

## [0.13.2] - 2026-04-08

### Added
- Added `x-openapi-skill` for operating X API v2 through UXC with OAuth2 PKCE user-context auth, app-only bearer guidance, and stream/poll workflow notes.

### Fixed
- Improved daemon startup by ignoring invalid or non-resumable persisted subscriptions instead of failing noisy restore paths.
- Tolerate sanitized subscription-store rewrite failures during daemon recovery so startup can continue after dropping bad records.
- Repaired npm release publishing and republish flows in the release workflow so `@holon-run/uxc-daemon-client` can be published reliably again.

## [0.13.1] - 2026-04-05

### Added
- Added poll subscription support for top-level array responses, making REST feeds like GitHub-style event arrays usable without wrapping them in an extra object.
- Added poll configuration support to the `@holon-run/uxc-daemon-client` package so local integrations can start poll-mode subscriptions through the daemon client.

### Fixed
- Improved poll-mode HTTP behavior with ETag handling, `304 Not Modified` support, and `x-poll-interval` response hints for adaptive polling against event feeds.
- Expanded docs and install examples to cover the v0.13 runtime/import surface and current patch release version.

## [0.13.0] - 2026-04-03

### Added
- Added schema-aware operation argument help, including stronger invocation examples and improved argument ergonomics.
- Added generated runtime client support with exported codegen schema and TypeScript client generation for the daemon/runtime surface.
- Added MCP-first config import, including `auto` source discovery, source-specific config parsing, default apply mode, and idempotent dedupe.
- Added source skill metadata support for generated links so linked commands can surface originating skill context.
- Added daemon session observability for in-flight request counts and link source metadata in `uxc daemon sessions`.

### Changed
- Reworked the docs and README into a docs-site-first product surface, including the new mdorigin-powered site at `uxc.holon.run`.
- Unified runtime lifecycle, artifact handling, and generated-client design around explicit internal decision notes for the `v0.13.0` milestone.

### Fixed
- Unified artifact compaction around preview + artifact metadata and aligned large-response handling with the new artifact contract.
- Improved daemon-backed MCP stdio lifecycle behavior and observability around reuse, idle TTL semantics, and session diagnostics.

## [0.12.8] - 2026-03-30

### Fixed
- Updated release workflow to upgrade npm before `publish-npm`, ensuring npm trusted publishing uses a compatible npm version.

## [0.12.7] - 2026-03-30

### Added
- Added daemon `can_reap` contract support for stdio session lifecycle handling.
- Added request-level timeout option to improve execution control on slow upstream calls.

## [0.12.6] - 2026-03-25

### Fixed
- Enforced the npm trusted publishing authentication path in the release workflow to avoid fallback token-based npm auth during package publish.

## [0.12.5] - 2026-03-25

### Fixed
- Preserve structured MCP tool errors end-to-end instead of collapsing them into a generic `EXECUTION_FAILED`, including daemon-backed execution and final CLI JSON output.
- Preserve structured MCP error details for Legacy SSE transport sessions and keep unstructured MCP JSON-RPC failures on the existing `EXECUTION_FAILED` fallback code.

## [0.12.4] - 2026-03-23

### Added
- Added `notion-public-openapi-skill` for direct Notion Public API access through UXC.
- Added the `@holon-run/uxc-daemon-client` Node.js SDK for daemon-backed UXC workflows.

### Changed
- Switched npm release publishing to GitHub Actions Trusted Publishing with provenance.

### Fixed
- Upgraded `rustls` and `reqwest` to the newer compatible stack used by the current release workflow and daemon SDK work.

## [0.12.3] - 2026-03-19

### Added
- Added `blocknative-openapi-skill`, `dexscreener-openapi-skill`, `helius-openapi-skill`, `hive-mcp-skill`, `mempool-space-openapi-skill`, `near-jsonrpc-skill`, and `nodit-openapi-skill`.
- Added nested file-path argument support so OpenAPI request bodies and parameter mappings can address structured file inputs more flexibly.
- Added MCP resource snapshot support for daemon-backed subscriptions.

### Changed
- Shared MCP subscription sessions with daemon-managed transports for more consistent live subscription behavior.
- Improved provider skill guidance across the README, skill index, and follow-up documentation for newer crypto, browser, and messaging skills.

### Fixed
- Added multipart/form-data request body support for OpenAPI execution, enabling Telegram and Feishu multipart upload workflows.
- Tightened multipart mixed-content selection behavior and related request-shape handling.

## [0.12.2] - 2026-03-16

### Fixed
- Preserve explicit empty MCP object arguments (`{}`) instead of collapsing them into omitted arguments, fixing Chrome DevTools MCP tools and other optional-object MCP inputs.

## [0.12.1] - 2026-03-16

> Note: `v0.12.0` was published, but it is not the recommended patch level for production use.
> Upgrade to `v0.12.1`.

### Changed
- Improved daemon-backed MCP stdio stability and observability with per-link idle TTL controls and richer live session inspection via `uxc daemon sessions`.

### Fixed
- Avoid reusing cached stdio sessions whose child process has already exited.
- Improved daemon session lifecycle logging and unhealthy-session diagnostics for stdio MCP reuse behavior.

## [0.12.0] - 2026-03-15

### Added
- Added daemon-backed provider-aware subscribe transports for Slack Socket Mode, Discord Gateway, and Feishu long connection, enabling live IM event intake through `uxc subscribe`.
- Added generic auth bootstrap for app-credential flows such as `app_id/app_secret -> bearer token`, with explicit `uxc auth bootstrap set|info|refresh|remove` commands and automatic runtime refresh.
- Added raw exchange WebSocket skills for Binance Spot and OKX public market streams.
- Added `ethereum-jsonrpc-skill` and `sui-jsonrpc-skill` for OpenRPC-backed reads plus runtime pubsub guidance.

### Changed
- Extended `uxc subscribe` from basic transport support to validated real-provider event intake across Telegram polling, Matrix `/sync`, Bitquery GraphQL subscriptions, exchange WebSocket feeds, Slack, Discord, and Feishu.
- Skill documentation now reflects validated subscribe usage for Telegram, Matrix, Slack, Discord, Feishu, Bitquery, Binance Spot WebSocket, and OKX Exchange WebSocket.
- README positioning and architecture snapshot now align with the “stable execution surface for agents” framing and current subscribe/runtime capabilities.

### Fixed
- Removed restrictive `file:` sink path checks so daemon-backed subscriptions can write to any explicit absolute path the user chooses.
- Fixed sparse Matrix `/sync` polling so missing timeline paths can be treated as empty batches instead of fatal poll failures.
- Improved GraphQL WebSocket compatibility so Bitquery live subscriptions succeed with explicit `_select` shapes.

## [0.11.1] - 2026-03-11

### Changed
- OpenAPI execution now supports Swagger 2.0 schema URLs more robustly, including correct operation base URL derivation and schema-endpoint stripping when building runtime paths.

### Fixed
- Fixed auth/signer injection behavior for public OpenAPI operations so non-auth endpoints are no longer polluted with signer/query parameters.
- Fixed Swagger 2.0 request-body execution and schema mapping for `in: body`/`in: formData` paths, with clearer unsupported handling for multipart file uploads.
- Fixed Swagger schema endpoint suffix matching by preferring longest endpoint patterns first to avoid incorrect URL stripping.

## [0.11.0] - 2026-03-09

### Added
- Added named auth `fields` for non-OAuth credentials and binding-level request signers, enabling multi-part auth setups such as API key + signing key.
- Added `ed25519_query_v1` alongside `hmac_query_v1` for signed query-style HTTP APIs, with Binance Spot testnet verified against live signed requests.
- Added `binance-web3-openapi-skill` for public Binance Web3 token discovery, rankings, audit, signals, and address position queries.
- Added `binance-spot-openapi-skill` with mainnet/testnet link patterns, signed account/order operations, and Binance Spot auth guidance for Ed25519 and HMAC keys.

### Changed
- OpenAPI execution now resolves auth bindings against the final operation URL, so path-scoped bindings such as `/api/v3` apply correctly to generated operations.
- OpenAPI schema fetches requested through `--schema-url` no longer inherit business auth/signers from endpoint bindings.

### Fixed
- Enabled standard HTTP response decompression (`gzip`, `brotli`, `deflate`) for reqwest-based adapters, fixing compressed API responses such as Binance Web3.
- Improved signer validation and help text so JSON signer configs, key-field usage, and mixed key-type pitfalls are surfaced more clearly.

## [0.10.0] - 2026-03-08

### Added
- Added API key query-parameter injection with `--query-param "<name>=<template>"` for HTTP-based protocols, enabling clean credential-based access to services such as Flipside MCP without embedding secrets in endpoint URLs.
- Added `bitquery-graphql-skill`.

### Changed
- CLI now detects daemon/CLI version mismatches after upgrades and automatically restarts the local daemon before continuing daemon-backed requests.

### Fixed
- Prevent stale daemon behavior after CLI upgrades by surfacing version mismatches and replacing the running daemon automatically.

## [0.9.0] - 2026-03-07

### Added
- Added schema-aware argument coercion and validation across protocols so `key=value` and positional JSON inputs are converted and checked against operation schemas before execution.
- Added legacy SSE MCP transport support.
- Added stdio child-process credential injection with `--inject-env NAME={{secret}}` and `uxc link --credential <credential_id>`.
- Added `thegraph-mcp-skill`, `thegraph-token-mcp-skill`, `dune-mcp-skill`, and `etherscan-mcp-skill`.

### Changed
- Stdio command parsing now supports single-quoted segments in command strings.
- Skill credential guidance now emphasizes agent-first setup for stdio MCP usage.

## [0.8.0] - 2026-03-06

### Added
- OAuth auth is now supported across OpenAPI, GraphQL, JSON-RPC, and gRPC in addition to MCP HTTP.
- Added non-interactive OAuth authorization-code flow with `uxc auth oauth start` and `uxc auth oauth complete` for agent-friendly two-step login.
- Added `uxc link --schema-url` so generated shortcuts can persist a default OpenAPI schema URL while still allowing runtime override.
- Added `uxc daemon restart` to simplify daemon lifecycle management.
- Added cache inspection and targeted invalidation with `uxc cache list` and `uxc cache clear --key`.
- Added `linear-mcp-skill` and expanded published skill coverage/documentation, including bilingual README updates and install guidance for `npx` and ClawHub.

### Changed
- Standardized skill naming around protocol-oriented MCP skill names such as `context7-mcp-skill` and `deepwiki-mcp-skill`.
- Discord/OpenAPI skill guidance now prefers Bot Token for primary auth and documents schema-persisted link usage.

### Fixed
- Repaired GraphQL mutation input object handling for nested mutation inputs.
- Stabilized MCP HTTP auth-required coverage flow in tests.

### CI
- Added skills validation and manual skill publish workflows.

## [0.7.1] - 2026-03-04

### Fixed
- Stabilized local E2E MCP tests by isolating test `HOME` so daemon state/socket conflicts from external runs do not cause release CI flakes.
- Kept test `HOME` path short (`/tmp/...`) to avoid Unix domain socket path length failures when daemon starts in tests.

## [0.7.0] - 2026-03-04

### Added
- MCP `call_result` output now includes `structuredContent` to preserve structured tool responses for downstream agents.
- Unified `okx-mcp-skill` with trial-key guidance and reusable usage patterns for market/onchain workflows.

### Changed
- API key auth now supports configurable header names (for example `OK-ACCESS-KEY`) instead of only `x-api-key`.
- Skill catalog/docs updated with renamed MCP wrapper skills and publish status notes.

## [0.6.0] - 2026-03-03

### Added
- Daemon exclusive state keys for MCP stdio session hand-off (`--daemon-exclusive` and `UXC_DAEMON_EXCLUSIVE`) to support safe process reuse/eviction across endpoints that share runtime state.
- `uxc link` support for persisting daemon exclusive keys in generated launchers.

### Changed
- Help/inference global-arg normalization now treats `--daemon-exclusive` as a true global option across dynamic forms.
- `UXC_DAEMON_EXCLUSIVE` parsing now avoids `C:\...` ambiguity on Windows by not using `:` splitting on native Windows.
- `~\\...` is now expanded for daemon exclusive keys in addition to `~/...`.

### Fixed
- Improve daemon busy-conflict diagnostics for exclusive keys with redacted owner details.
- Allow stale schema cache fallback in help flow when runtime invocation fails, improving resilience for degraded/offline targets.

### Removed
- Official Windows native support; UXC should be run through WSL on Windows hosts.

## [0.5.3] - 2026-03-02

> Note: `v0.5.0`, `v0.5.1`, and `v0.5.2` were intermediate tags that were not released.
> `v0.5.3` is the first published `0.5.x` release and includes all changes listed below.

### Added
- `uxcd` runtime daemon with auto-start endpoint execution path and MCP session reuse (stdio + HTTP).
- Daemon troubleshooting logs with basic rotation for easier local diagnostics.
- Playwright MCP wrapper skill and validation script to exercise stdio-based MCP usage.
- Expanded integration coverage for offline cache fallback, daemon reuse, and daemon logging.

### Changed
- Prefer schema cache-first resolution across protocols for help and execution paths to improve reliability.
- Authentication model now supports a dual-track approach: local convenience storage plus external secret sources (for example `env`/`op`) for advanced users.

### Fixed
- Improve daemon idle cleanup to avoid global lock stalls under load.
- Add MCP stdio request timeout to prevent indefinite hangs.
- Stabilize MCP stdio framing/transport behavior for large payloads.
- Fix Windows release builds by fully gating Unix domain socket usage behind `cfg(unix)`.

### Documentation
- Update Playwright MCP skill guidance for shared profile usage.

## [0.4.2] - 2026-02-28

### Changed
- Rename product title from "Universal X-Protocol Call" to "Universal X-Protocol CLI" across CLI help/about text, package metadata, Homebrew formula description, and docs.

## [0.4.1] - 2026-02-28

### Fixed
- Use a relative `.claude/skills` symlink (`../skills`) so `cargo publish` can archive the package in CI environments.

## [0.4.0] - 2026-02-28

### Changed
- Endpoint CLI interaction is now single-path and help-first:
  - `uxc <host> -h`
  - `uxc <host> <operation_id> -h`
  - `uxc <host> <operation_id> key=value | '{...}'`

### Removed
- Legacy endpoint command forms have been removed:
  - `uxc <host> list`
  - `uxc <host> describe <operation_id>`
  - `uxc <host> call <operation_id> ...`
  - `uxc <host> inspect`
- Endpoint `help` word alias is removed; `help` is treated as a literal operation name in endpoint routing.

## [0.3.0] - 2026-02-27

### Added
- `host_help` now includes MCP service metadata to improve tool discovery context for agents
- Added and refined Notion MCP skill workflows with reusable OAuth/binding guidance

### Changed
- CLI payload input is standardized on `--input-json` (with optional positional JSON object)
- Help commands are unified to JSON output (`uxc`, `uxc help`, `uxc <host> help`, and subcommand help)
- Help guidance now uses `examples` instead of `data.next` for follow-up commands

### Fixed
- MCP HTTP probing now attempts OAuth refresh before protocol fallback, reducing false negatives
- HTTP client construction now guards proxy edge cases with `no_proxy` fallback handling
- Homebrew tap update script now uses token-based authenticated push

## [0.2.0] - 2026-02-27

### Added
- OAuth `authorization_code` + PKCE login flow for MCP HTTP (`uxc auth oauth login --flow authorization_code`)
- OAuth discovery fallback via `/.well-known/oauth-protected-resource` when `WWW-Authenticate` metadata is missing

### Changed
- Authentication model refactored to credential + binding storage in JSON files:
  - `~/.uxc/credentials.json`
  - `~/.uxc/auth_bindings.json`
- Auth CLI redesigned around credential/binding operations (`uxc auth credential ...`, `uxc auth binding ...`)

### Fixed
- MCP OAuth compatibility improvements for real providers (device polling and discovery behavior)
- OpenAPI GitHub `GET /user` execution decode handling
- Local E2E/contract test coverage and stability improvements across protocols

## [0.1.1] - 2026-02-25

### Fixed
- `call --help` no longer conflicts with clap auto-help; operation help uses `--op-help`
- CLI failures now return structured JSON error envelope
- gRPC detection no longer treats common ports as implicit gRPC
- gRPC `execute` no longer returns placeholder payload
- OpenAPI fetch now reuses discovered schema endpoint (`/swagger.json`, `/api-docs`, etc.)
- MCP stdio request/response correlation restored
- MCP HTTP endpoint discovery now probes host-level endpoints
- Auth integration tests now isolate `HOME` mutations with a process-wide lock

### Changed
- Enabled HTTPS support for HTTP-based adapters via `reqwest` + `rustls-tls`

## [0.1.0] - 2026-02-23

### Added

#### Authentication Profiles
- Multiple authentication profile storage with `uxc auth set` command
- Support for Bearer token authentication
- Support for API key authentication (X-API-Key header)
- Support for Basic HTTP authentication
- Profile management commands: `list`, `set`, `remove`, `info`
- `--profile` CLI flag for selecting profiles
- `UXC_PROFILE` environment variable support
- Profile selection precedence: CLI flag > env var > "default"
- API key masking in sensitive outputs

#### Protocol Support
- OpenAPI/Swagger specification support with full HTTP method coverage
- GraphQL API support with introspection and query execution
- gRPC service support with server reflection
- MCP (Model Context Protocol) server support with stdio and HTTP transports

#### CLI Features
- `uxc <url> list` - List available operations for any protocol
- `uxc <url> call <operation>` - Execute operations with parameters
- `uxc <url> inspect` - Inspect endpoint schema and capabilities
- `uxc auth` commands - Manage authentication profiles
- `uxc cache stats|clear` - View and clear schema cache
- JSON output envelope for `call` success/failure
- Schema caching with configurable TTL
- Cache configuration via `--cache-ttl` flag

#### Developer Experience
- Automatic protocol detection from URLs
- Built-in schema caching to reduce network calls
- Comprehensive error messages

#### Configuration
- Profile storage in `~/.uxc/profiles.toml`
- Schema cache in `~/.uxc/cache/`
- Environment variable support for all major settings
- TOML-based configuration format

### Security
- Input validation for profile names
- API key masking in logs and outputs
- Secure profile storage (non-encrypted in v0.1.0, encryption planned for v0.2.0)

### Technical
- Built with Rust 2021 edition
- Async runtime powered by Tokio 1.35
- Zero-copy parsing where possible
- Cross-platform support (Linux, macOS, Windows)

### Known Limitations
- gRPC invocation currently supports unary calls only
- gRPC runtime calls require `grpcurl` binary on PATH
- Profile encryption not implemented (planned for v0.2.0, see Issue #29)
- No per-endpoint profile configuration yet

### Documentation
- Comprehensive help text for all commands
- Usage examples in command descriptions
- Clear error messages with suggestions

## [0.0.1] - Initial Release

### Added
- Initial project structure
- Basic CLI framework
- Protocol detection infrastructure

---

[Unreleased]: https://github.com/holon-run/uxc/compare/v0.27.0...HEAD
[0.27.0]: https://github.com/holon-run/uxc/compare/v0.26.0...v0.27.0
[0.26.0]: https://github.com/holon-run/uxc/compare/v0.25.0...v0.26.0
[0.25.0]: https://github.com/holon-run/uxc/compare/v0.24.0...v0.25.0
[0.24.0]: https://github.com/holon-run/uxc/compare/v0.23.1...v0.24.0
[0.23.1]: https://github.com/holon-run/uxc/compare/v0.22.0...v0.23.1
[0.15.8]: https://github.com/holon-run/uxc/releases/tag/v0.15.8
[0.15.7]: https://github.com/holon-run/uxc/releases/tag/v0.15.7
[0.15.6]: https://github.com/holon-run/uxc/releases/tag/v0.15.6
[0.15.5]: https://github.com/holon-run/uxc/releases/tag/v0.15.5
[0.15.4]: https://github.com/holon-run/uxc/releases/tag/v0.15.4
[0.15.3]: https://github.com/holon-run/uxc/releases/tag/v0.15.3
[0.15.2]: https://github.com/holon-run/uxc/releases/tag/v0.15.2
[0.15.1]: https://github.com/holon-run/uxc/releases/tag/v0.15.1
[0.15.0]: https://github.com/holon-run/uxc/releases/tag/v0.15.0
[0.14.0]: https://github.com/holon-run/uxc/releases/tag/v0.14.0
[0.13.3]: https://github.com/holon-run/uxc/releases/tag/v0.13.3
[0.13.2]: https://github.com/holon-run/uxc/releases/tag/v0.13.2
[0.13.1]: https://github.com/holon-run/uxc/releases/tag/v0.13.1
[0.13.0]: https://github.com/holon-run/uxc/releases/tag/v0.13.0
[0.12.2]: https://github.com/holon-run/uxc/releases/tag/v0.12.2
[0.12.1]: https://github.com/holon-run/uxc/releases/tag/v0.12.1
[0.12.0]: https://github.com/holon-run/uxc/releases/tag/v0.12.0
[0.11.1]: https://github.com/holon-run/uxc/releases/tag/v0.11.1
[0.11.0]: https://github.com/holon-run/uxc/releases/tag/v0.11.0
[0.10.0]: https://github.com/holon-run/uxc/releases/tag/v0.10.0
[0.9.0]: https://github.com/holon-run/uxc/releases/tag/v0.9.0
[0.8.0]: https://github.com/holon-run/uxc/releases/tag/v0.8.0
[0.7.1]: https://github.com/holon-run/uxc/releases/tag/v0.7.1
[0.7.0]: https://github.com/holon-run/uxc/releases/tag/v0.7.0
[0.6.0]: https://github.com/holon-run/uxc/releases/tag/v0.6.0
[0.5.3]: https://github.com/holon-run/uxc/releases/tag/v0.5.3
[0.4.2]: https://github.com/holon-run/uxc/releases/tag/v0.4.2
[0.4.1]: https://github.com/holon-run/uxc/releases/tag/v0.4.1
[0.4.0]: https://github.com/holon-run/uxc/releases/tag/v0.4.0
[0.3.0]: https://github.com/holon-run/uxc/releases/tag/v0.3.0
[0.2.0]: https://github.com/holon-run/uxc/releases/tag/v0.2.0
[0.1.1]: https://github.com/holon-run/uxc/releases/tag/v0.1.1
[0.1.0]: https://github.com/holon-run/uxc/releases/tag/v0.1.0
[0.0.1]: https://github.com/holon-run/uxc/releases/tag/v0.0.1
