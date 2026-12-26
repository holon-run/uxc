# Embedded Rust MCP client

Rust applications can depend directly on `uxc-mcp` to use MCP in process on a
Tokio runtime. This does not pull in the UXC CLI, daemon, or SQLite.
Streamable HTTP supports HTTPS via rustls without depending on the root `uxc`
crate. Existing users of `uxc::mcp` can continue to use that API.

## Connect and discover

Configure `McpConnectOptions` with `McpEndpoint::Stdio` (program, literal
arguments, and optional child environment overrides) or
`McpEndpoint::StreamableHttp` (complete URL and explicit auth choice). Only
launch trusted local programs: stdio inherits the process environment, and UXC
does not sandbox the child.

```rust
use uxc_mcp::{McpClient, McpConnectOptions, McpEndpoint, McpError, McpHttpAuth};

async fn inspect(url: String) -> Result<(), McpError> {
    let mut client = McpClient::connect(McpConnectOptions::new(
        McpEndpoint::StreamableHttp { url, auth: McpHttpAuth::Anonymous },
    )).await?;
    let result = async {
        let discovery = client.discover().await?;
        println!("Negotiated {}", discovery.protocol_version);
        for tool in client.list_tools().await? {
            println!("{}", tool.name);
        }
        Ok::<_, McpError>(())
    }.await;
    let closed = client.close().await;
    result?;
    closed
}
```

From a UXC checkout, run the independent Cargo consumer against the repository's
stdio fixture:

```sh
cargo build --locked --features test-server --bin uxc-test-mcp-stdio-server
CARGO_TARGET_DIR="$PWD/target" cargo run --manifest-path examples/embedded-mcp/Cargo.toml -- \
  "$PWD/target/debug/uxc-test-mcp-stdio-server"
```

## Authentication and session lifetime

- `Anonymous` never reads UXC authentication settings. The root crate's
  `uxc::mcp::McpHttpAuth::Profile("my-profile".into())` still loads an explicit
  UXC credential by name, without looking up host bindings or performing
  interactive login.
- Embedding applications can select `McpHttpAuth::Managed(ManagedCredentials)`
  to keep authentication entirely in process. Construct bearer or basic
  credentials with `ManagedCredentials::bearer` or `ManagedCredentials::basic`;
  this path does not read or write `~/.uxc/`. With an attached
  `uxc_mcp::CredentialProvider`, `credentials()` supplies the entire current
  snapshot before every HTTP send. The host can renew and persist credentials
  there. After an explicit HTTP 401, `refresh_after_unauthorized` receives the
  rejected snapshot. Its default implementation re-reads current credentials;
  override it to force OAuth refresh or return `Ok(None)` to opt out. The
  client replays the request at most once, using the returned snapshot only
  if it changes the HTTP authentication. Refresh and persistence remain
  host-owned. A 403 does not trigger a retry. Use `McpError::is_authentication()`
  for both local credential failures and remote HTTP 401/403. Neither falls
  back to static credentials.
- For a host-managed profile, use `uxc_mcp::McpHttpAuth::Profile { profile, handle }`
  with an already resolved `Profile` (boxed) and an `HttpAuthHandle`. The
  injected handle controls pre-request refresh and persistence; `uxc-mcp`
  never loads a named profile itself.
- Reuse one client serially with `&mut self`. Discovery is a snapshot of the
  established handshake, not a liveness check. The client tries modern
  Streamable HTTP discovery, and can negotiate legacy Streamable HTTP on the
  same URL. It does not follow redirects or switch to the separate legacy SSE
  transport. SSE-framed responses to normal Streamable HTTP POSTs are supported.
- The defaults are 30 seconds to connect, 30 seconds per request, and 5 seconds
  to close. Configure these independently with `McpTimeouts`. The request budget
  includes all automatic `tools/list` pages and any Events routing lookups.
  After timeout, disconnection, or cancellation of an in-flight request,
  explicitly close and reconnect; there is no automatic replay.
- Await `close` even if a request failed. Stdio closes stdin, then terminates and
  reaps the direct child if needed; descendant processes are not managed.
  Stateful HTTP sends an authenticated DELETE, subject to the 401 rule above.
  A 404 (already gone) or 405
  (termination not supported) is accepted. Local resources are released even
  on close failure; a failed handshake or a dropped/expired close future does
  not guarantee remote termination. `Drop` alone is best effort.

### Error classification

`McpError` does not expose raw remote diagnostics, credentials, URLs, or
response bodies, except for the untrusted `events/stream` rejection message
described below. `McpError::Remote` carries classified response metadata in
`McpRemoteFailure`; use the following accessors on `McpError` rather than
matching the old variants to classify remote failures:

| Metadata | Accessor | Source |
| --- | --- | --- |
| `json_rpc_code` | `json_rpc_code()` | Numeric `error.code` from the JSON-RPC response envelope; `None` if there was no JSON-RPC error. |
| `category` | `remote_category(&[...])` | Validated `error.data.code`. It returns only a matching identifier from the host's fixed allowlist, otherwise `None`. The category is a diagnostic hint, not an authenticated assertion. |
| `http_status` | `http_status()` | Status observed by the HTTP transport and captured on the failure, never a status supplied in `error.data`. A JSON-RPC error can have HTTP 200; stdio has no HTTP status. |
| `session_expired` | `is_disconnected()` | The transport marks a 404 for an established HTTP session as expired. The same predicate also covers an already disconnected client. |

| Failure | Classification |
| --- | --- |
| Rejected credentials (HTTP 401/403) | `Remote`; `is_authentication()` is true and `http_status()` reports the rejection. A local credential failure remains `Authentication` without an HTTP status. |
| Expired HTTP session | `Remote`; `is_disconnected()` is true and `http_status()` reports 404. Subsequent calls on the unusable client return `Disconnected` without remote metadata. |
| JSON-RPC error response | `Remote` if it carries a valid category or captured HTTP status; otherwise `Protocol` with the numeric code. Read the code with `json_rpc_code()` in either case. |
| Invalid response without classified remote metadata, or local timeout | Respectively `Protocol` without a JSON-RPC code, or `Timeout`. |

One accessor returns raw server text. `stream_rejection_message()` returns
the untrusted `error.message` when the server rejected an `events/stream`
request before the active confirmation (`Some`, empty when the server sent an
empty message), and `None` for every other failure. The text is
server-controlled and may contain credentials. `Debug` and `Display` never
include it, and the error classification is unchanged. Sanitize it (a single
line, credentials redacted, bounded length) before displaying or storing it.

## Events: caller-owned scheduling and cursors

Check `discover().await?.capabilities.events`. `list_events_page` returns a
single catalog page. Pass `next_cursor` into the next listing if you want
another page. `poll_events_once` sends one poll and returns event data, the
returned checkpoint `cursor`, and scheduling hints; it does not poll again.
An absent capability returns `McpError::UnsupportedCapability` without sending
an Events RPC.

**Rust migration:** `PollEventsResult::cursor` is now `Option<String>` in
both `uxc_mcp::mcp` and `uxc::mcp`. A missing or JSON `null` cursor is `None`;
any string, including `""`, is `Some(cursor)` unchanged. If you previously
wrapped the returned `String` in `Some`, use the returned option directly
instead. Use `result.cursor.as_deref()` when matching a borrowed `Option<&str>`.
A different JSON type produces `McpError::PollCursorType`; the error includes
only the field and the expected and actual types, with no response data or
JSON-RPC error code.

For example, Holon can load a stored checkpoint, pass it via `PollEventsParams`,
and apply the returned `cursor` only after recording the events durably and
applying its own deduplication and gap policy. The page cursor and poll checkpoint
are separate opaque values. `has_more` and `next_poll_ms` are hints for Holon's
scheduler, not instructions to UXC. The client does not store cursors,
acknowledge events, or schedule polls on its own.

`EventItem` preserves the optional server-provided `entityKey` and
`operationKey` strings on both poll and push deliveries. They are transport
metadata only: the client never derives them from `data`, does not deduplicate
by them, and re-serializing an item keeps the same camelCase names while
omitting keys the server did not send. Existing `eventId`, `cursor`, and
`data` values are unchanged.

## Event streams: SEP-3415 push subscriptions

When the server advertises the Events extension, `open_event_stream` sends one
`events/stream` request for an event descriptor whose `delivery` includes
`"stream"` and waits for the initial `notifications/events/active`
confirmation within the normal request budget. It returns an `EventStream`
that is read with `EventStream::recv` without holding the client, so requests,
calls, and other streams on the same client keep working while this one is
idle, slow, or closed. The stream itself is long-lived: no request timeout
applies to its lifetime, and heartbeats are the liveness signal.

`recv` returns `Event`, `Heartbeat`, and per-occurrence `Error` messages in
arrival order. Frames the server sent before the `Active` confirmation are
delivered ahead of it. All server-supplied fields are untrusted. The stream
ends with exactly one final message:

- `Terminated`: the server ended the subscription normally, with
  `notifications/events/terminated` or a successful final response.
- `Ended { reason }`: the subscription ended without a normal termination.
  `Disconnected` means the connection or the response ended, so the
  server-side subscription state is unknown. `Overflow` means the reader fell
  behind and events were lost. `Rejected` carries the server's final JSON-RPC
  error.

Messages buffered before an end are delivered first, including when the client
is closed or the connection drops, and `recv` returns `None` after the end.
Closing or dropping the stream then sends nothing to the server. A
`notifications/events/terminated` ends its stream as soon as it arrives:
notifications sent later for that subscription are dropped, and a final
response that follows is ignored.

Any number of streams may be open on one client. The connection routes each
`notifications/events/*` message by its subscription id into the owning
stream's bounded mailbox, so a slow reader never blocks another stream or a
request. `StreamEventsParams::with_buffer_capacity` sets the mailbox size (256
frames by default, never below 1). When the mailbox is full, heartbeats are
dropped and any other frame ends that stream with `Overflow`. Events
notifications whose subscription id is missing, unknown, or already closed are
dropped and counted by `McpClient::dropped_event_notifications`; they never
reach another stream or the shared notification queue.

`EventStream::latest_cursor` reports the newest observed cursor so the caller
can resume after an end by opening a new stream with
`StreamEventsParams::cursor`; reconnection and backoff policy belong to the
host application. `EventStream::close` cancels only that subscription
(`notifications/cancelled` on stdio, an aborted response on Streamable HTTP),
and dropping the stream does the same. Closing the client ends every open
stream.
