use hyper::body::Bytes;
use hyper::service::{make_service_fn, service_fn};
use hyper::{Body, Request, Response, Server};
use serde_json::{json, Value};
use serial_test::serial;
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uxc::mcp::{
    CollectEventsParams, EventConsumptionMode, EventGapKind, EventRecoveryMode, EventStream,
    EventStreamEndReason, EventStreamMessage, ListEventsParams, ManagedCredentials, McpClient,
    McpConnectOptions, McpEndpoint, McpError, McpHttpAuth, McpRemoteErrorScope, PollEventsParams,
    ResolveEventParams, StdioEnvMode, StreamEventsParams,
};

const SECRET: &str = "sensitive-fixture-value";
const SESSION: &str = "fixture-session";
const EXTENSION: &str = "io.modelcontextprotocol/events";
const EVENT: &str = "notifications/events/event";
/// Upper bound for any wait, so a lost wake-up fails the test instead of
/// hanging it.
const WAIT: Duration = Duration::from_secs(5);

#[cfg(target_os = "linux")]
#[tokio::test]
async fn stdio_passes_literal_args_and_reaps_a_child_that_ignores_eof() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    // After EOF, replace the shell with a long sleep under the same PID so
    // close must kill and reap it, not just wait for a cooperative server.
    let script = r#"
        [ "$1" = 'two words; not shell code' ] || exit 2
        printf '%s\n' "$$" > "$FIXTURE_PID_FILE" || exit 3
        IFS= read -r request || exit 4
        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"stdio-fixture","version":"1"}}}'
        while IFS= read -r request; do :; done
        exec sleep 60
    "#;
    let mut options = McpConnectOptions::new(McpEndpoint::Stdio {
        program: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            script.into(),
            "stdio-fixture".into(),
            "two words; not shell code".into(),
        ],
        env_overrides: [(
            "FIXTURE_PID_FILE".into(),
            pid_file
                .to_str()
                .expect("fixture path must be UTF-8")
                .into(),
        )]
        .into(),
    });
    options.timeouts.close = Duration::from_secs(1);
    let mut client = McpClient::connect(options).await.unwrap();
    let pid = std::fs::read_to_string(pid_file).unwrap();
    let proc_path = std::path::Path::new("/proc").join(pid.trim());
    assert!(proc_path.is_dir());
    let discovery = client.discover().await.unwrap();
    assert_eq!(discovery.server_info.unwrap().name, "stdio-fixture");
    client.close().await.unwrap();
    assert!(
        !proc_path.exists(),
        "the direct child must have been reaped"
    );
}

/// Open `events/stream` responses named `live:<name>`, each kept open until
/// the test sends its last frame or releases it.
type LiveResponses = Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<hyper::body::Sender>>>>>;

struct Fixture {
    url: String,
    seen: Arc<Mutex<Vec<String>>>,
    live: LiveResponses,
    /// Subscription id of the request that opened each live stream.
    subscriptions: Arc<Mutex<HashMap<String, Value>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone, Copy, Default)]
struct Behavior {
    modern: bool,
    strict_session: bool,
    events: bool,
    authenticated: bool,
    non_mcp: bool,
    connect_delay: bool,
    expired: bool,
    timeout_catalog: bool,
    delete_status: Option<u16>,
    delete_delay: bool,
    reject_poll: bool,
}

impl Fixture {
    fn start(behavior: Behavior) -> Self {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let state = seen.clone();
        let live: LiveResponses = Arc::new(Mutex::new(HashMap::new()));
        let subscriptions = Arc::new(Mutex::new(HashMap::new()));
        let live_state = Arc::clone(&live);
        let subscriptions_state = Arc::clone(&subscriptions);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!(
            "http://{}/mcp?token={SECRET}",
            listener.local_addr().unwrap()
        );
        let server = Server::from_tcp(listener)
            .unwrap()
            .serve(make_service_fn(move |_| {
                let state = state.clone();
                let live = live_state.clone();
                let subscriptions = subscriptions_state.clone();
                async move {
                    Ok::<_, Infallible>(service_fn(move |request| {
                        let state = state.clone();
                        let live = live.clone();
                        let subscriptions = subscriptions.clone();
                        async move {
                            Ok::<_, Infallible>(
                                reply(request, state, behavior, &live, &subscriptions).await,
                            )
                        }
                    }))
                }
            }));
        let task = tokio::spawn(async move { server.await.unwrap() });
        Self {
            url,
            seen,
            live,
            subscriptions,
            task,
        }
    }

    fn options(&self, auth: McpHttpAuth) -> McpConnectOptions {
        McpConnectOptions::new(McpEndpoint::StreamableHttp {
            url: self.url.clone(),
            auth,
        })
    }

    fn methods(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }

    /// Subscription id of the request that opened `live:<name>`, once the
    /// server has seen the request.
    async fn subscription(&self, name: &str) -> Value {
        tokio::time::timeout(WAIT, async {
            loop {
                if let Some(id) = self.subscriptions.lock().unwrap().get(name).cloned() {
                    return id;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the client never opened the stream")
    }

    /// Send one JSON-RPC message as an SSE frame on the response of
    /// `live:<name>`. Returns `false` once the client released the response.
    async fn live_frame(&self, name: &str, message: &Value) -> bool {
        self.live_frames(name, std::slice::from_ref(message)).await
    }

    /// Send JSON-RPC messages as SSE frames of one write on the response of
    /// `live:<name>`, so the client routes them back to back. Returns `false`
    /// once the client released the response.
    async fn live_frames(&self, name: &str, messages: &[Value]) -> bool {
        let sender = tokio::time::timeout(WAIT, async {
            loop {
                if let Some(sender) = self.live.lock().unwrap().get(name).cloned() {
                    return sender;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the client never opened the stream");
        let frames: String = messages
            .iter()
            .map(|message| format!("event: message\ndata: {message}\n\n"))
            .collect();
        let mut sender = sender.lock().await;
        sender.send_data(Bytes::from(frames)).await.is_ok()
    }

    /// Send a `notifications/events/*` message for `subscription` on the
    /// response of `live:<name>`.
    async fn live_notify(
        &self,
        name: &str,
        subscription: &Value,
        method: &str,
        params: Value,
    ) -> bool {
        self.live_notify_each(name, subscription, method, &[params])
            .await
    }

    /// Send the same `notifications/events/*` method for `subscription` once
    /// per item of `params`, in one write.
    async fn live_notify_each(
        &self,
        name: &str,
        subscription: &Value,
        method: &str,
        params: &[Value],
    ) -> bool {
        let messages: Vec<Value> = params
            .iter()
            .map(|params| {
                let mut params = params.clone();
                params["_meta"] = json!({"io.modelcontextprotocol/subscriptionId": subscription});
                json!({"jsonrpc": "2.0", "method": method, "params": params})
            })
            .collect();
        self.live_frames(name, &messages).await
    }

    /// End the response of `live:<name>` without a final result.
    fn live_disconnect(&self, name: &str) {
        self.live.lock().unwrap().remove(name);
    }
}

fn response(status: u16, body: impl Into<Body>) -> Response<Body> {
    Response::builder()
        .status(status)
        .body(body.into())
        .unwrap()
}

async fn reply(
    request: Request<Body>,
    seen: Arc<Mutex<Vec<String>>>,
    behavior: Behavior,
    live: &LiveResponses,
    subscriptions: &Arc<Mutex<HashMap<String, Value>>>,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let body = hyper::body::to_bytes(body).await.unwrap();
    let rpc: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let method = rpc["method"].as_str().unwrap_or(parts.method.as_str());
    seen.lock().unwrap().push(method.to_owned());

    let authorized = parts
        .headers
        .get("authorization")
        .and_then(|h| h.to_str().ok());
    if behavior.authenticated && authorized != Some("Bearer sensitive-fixture-value") {
        return Response::builder()
            .status(401)
            .header(
                "www-authenticate",
                format!("Bearer resource_metadata=\"https://example.invalid/{SECRET}\""),
            )
            .body(Body::from(SECRET))
            .unwrap();
    }
    if behavior.reject_poll && method == "events/poll" {
        return response(401, SECRET);
    }
    if behavior.non_mcp {
        return response(200, format!("<html>{SECRET}</html>"));
    }
    if behavior.connect_delay && method == "server/discover" {
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    if behavior.modern && method != "server/discover" {
        let session_hdr = parts
            .headers
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok());
        if behavior.strict_session {
            if session_hdr != Some(SESSION) {
                return response(404, "missing or invalid session");
            }
            if parts
                .headers
                .get("mcp-protocol-version")
                .and_then(|v| v.to_str().ok())
                != Some("2026-07-28")
            {
                return response(400, "missing modern protocol version");
            }
            if method != "DELETE"
                && parts
                    .headers
                    .get("mcp-method")
                    .and_then(|v| v.to_str().ok())
                    != Some(method)
            {
                return response(400, "missing modern method header");
            }
        } else if session_hdr.is_some() {
            return response(400, "unexpected session header on stateless modern server");
        }
    }
    if !behavior.modern && !matches!(method, "server/discover" | "initialize") {
        if parts
            .headers
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            != Some(SESSION)
            || parts
                .headers
                .get("mcp-protocol-version")
                .and_then(|v| v.to_str().ok())
                != Some("2025-11-25")
        {
            return response(400, "missing session or version");
        }
    }
    if method == "DELETE" {
        if behavior.delete_delay {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        return response(behavior.delete_status.unwrap_or(204), "");
    }
    if method == "notifications/initialized" {
        return response(202, "");
    }
    if behavior.expired && method == "tools/list" {
        return response(404, SECRET);
    }
    if behavior.events && method == "events/stream" {
        // `live:<name>`: the response stays open and the test sends every
        // frame, so several streams can be driven independently.
        if let Some(name) = rpc["params"]["name"]
            .as_str()
            .and_then(|name| name.strip_prefix("live:"))
        {
            let name = name.to_owned();
            subscriptions
                .lock()
                .unwrap()
                .insert(name.clone(), rpc["id"].clone());
            let (sender, body) = Body::channel();
            live.lock()
                .unwrap()
                .insert(name, Arc::new(tokio::sync::Mutex::new(sender)));
            return Response::builder()
                .header("content-type", "text/event-stream")
                .body(body)
                .unwrap();
        }
    }
    let mut capabilities = json!({"tools": {}});
    if behavior.events {
        capabilities["extensions"] = json!({(EXTENSION): {}});
    }
    let result = match method {
        "server/discover" if behavior.modern => json!({
            "supportedVersions": ["2026-07-28"],
            "capabilities": capabilities,
            "serverInfo": {"name": "embedded-http", "version": "1"}
        }),
        "server/discover" => {
            return response(
                200,
                json!({
                    "jsonrpc": "2.0", "id": rpc["id"],
                    "error": {"code": -32601, "message": SECRET}
                })
                .to_string(),
            );
        }
        "initialize" => json!({
            "protocolVersion": "2025-11-25",
            "capabilities": capabilities,
            "serverInfo": {"name": "embedded-http", "version": "1"}
        }),
        "tools/list" if behavior.timeout_catalog => {
            tokio::time::sleep(Duration::from_millis(250)).await;
            json!({"tools": [], "nextCursor": "next"})
        }
        "tools/list" if rpc["params"]["cursor"] == "next" => json!({"tools": [{"name": "two"}]}),
        "tools/list" => json!({"tools": [{"name": "one"}], "nextCursor": "next"}),
        "events/list" if rpc["params"]["cursor"] == "page+/=" => {
            json!({"events": [{
                "name": "reading",
                "delivery": ["poll"],
                "_meta": {
                    "io.holon.consumption": {
                        "schemaVersion": 1,
                        "mode": "exclusive_single_consumer",
                        "recovery": "offset"
                    }
                }
            }]})
        }
        "events/resolve" if behavior.events => json!({
            "schemaVersion": 1,
            "consumption": {
                "mode": "exclusive_single_consumer",
                "recovery": "offset"
            },
            "verifiedUpstream": {
                "environment": "api.telegram.org",
                "principalKind": "telegram_bot",
                "principalId": "7700112233"
            },
            "stream": {
                "streamId": "updates",
                "intakeScopeDigest": "sha256:tg",
                "intakeArguments": {}
            },
            "route": { "schemaVersion": 1, "mode": "match_all" }
        }),
        "events/collect" if behavior.events && rpc["params"]["streamId"] == "conflict" => {
            return response(
                200,
                json!({
                    "jsonrpc": "2.0", "id": rpc["id"],
                    "error": {
                        "code": -32000, "message": SECRET,
                        "data": {
                            "schemaVersion": 1,
                            "code": "GET_UPDATES_CONFLICT",
                            "scope": "host",
                            "retryable": true,
                            "retryAfterMs": 2000
                        }
                    }
                })
                .to_string(),
            );
        }
        "events/collect" if behavior.events => json!({
            "schemaVersion": 1,
            "streamId": "updates",
            "events": [],
            "cursor": "",
            "hasMore": false,
            "gap": {
                "kind": "live_disconnect",
                "replayable": false,
                "reason": "reconnected",
                "sinceCursor": "c1",
                "observedAt": "2026-12-16T08:41:00Z"
            }
        }),
        "events/stream" if behavior.events => {
            let subscription = rpc["id"].clone();
            let frame = |value: Value| format!("event: message\ndata: {}\n\n", value);
            let body = [
                frame(json!({
                    "jsonrpc": "2.0", "method": "notifications/events/active",
                    "params": {
                        "cursor": "stream-1", "heartbeatMs": 50,
                        "_meta": {"io.modelcontextprotocol/subscriptionId": subscription}
                    }
                })),
                frame(json!({
                    "jsonrpc": "2.0", "method": "notifications/events/event",
                    "params": {
                        "eventId": "reading-9", "name": "reading", "data": {"value": 7},
                        "cursor": "stream-2",
                        "entityKey": "example:comment:42",
                        "operationKey": "example:comment:42:created",
                        "_meta": {"io.modelcontextprotocol/subscriptionId": subscription}
                    }
                })),
                frame(json!({
                    "jsonrpc": "2.0", "method": "notifications/events/heartbeat",
                    "params": {
                        "cursor": "stream-2",
                        "_meta": {"io.modelcontextprotocol/subscriptionId": subscription}
                    }
                })),
                frame(json!({"jsonrpc": "2.0", "id": rpc["id"], "result": {}})),
            ]
            .concat();
            return Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from(body))
                .unwrap();
        }
        "events/list" => json!({"events": [], "nextCursor": "page+/="}),
        "events/poll" if rpc["params"]["arguments"]["fixturePage"] == "missing" => {
            json!({"events": []})
        }
        "events/poll" if rpc["params"]["arguments"]["fixturePage"] == "null" => {
            json!({"events": [], "cursor": null})
        }
        "events/poll" if rpc["params"]["arguments"]["fixturePage"] == "invalid" => {
            json!({"events": [], "cursor": {"secret": SECRET}})
        }
        "events/poll" if rpc["params"]["cursor"] == "opaque+/=" => json!({
            "events": [{
                "eventId": "reading-1", "name": "reading", "data": {"value": 4},
                "entityKey": "example:comment:42",
                "operationKey": "example:comment:42:created",
                "_meta": {"groupKey": "reading", "summary": "value changed"}
            }],
            "cursor": "next+/=", "hasMore": true, "nextPollMs": 123,
        }),
        "tools/call" if rpc["params"]["name"] == "one" => json!({
            "content": [{"type": "text", "text": "ok"}],
            "structuredContent": {"sum": 2},
            "requestState": "opaque-state",
            "_meta": {"subject": "fixture"}
        }),
        "tools/call" => json!({"isError": true, "content": [{"type": "text", "text": "boom"}]}),
        "events/poll" => {
            return response(
                200,
                json!({
                    "jsonrpc": "2.0", "id": rpc["id"],
                    "error": {"code": -32026, "message": SECRET, "data": {"secret": SECRET}}
                })
                .to_string(),
            )
        }
        _ => return response(500, "unexpected request"),
    };
    let reply = json!({"jsonrpc": "2.0", "id": rpc["id"], "result": result}).to_string();
    if method == "tools/list" {
        return Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from(format!("data: {reply}\n\n")))
            .unwrap();
    }
    if method == "initialize"
        || (method == "server/discover" && behavior.modern && behavior.strict_session)
    {
        return Response::builder()
            .header("mcp-session-id", SESSION)
            .body(Body::from(reply))
            .unwrap();
    }
    response(200, reply)
}

async fn connect(fixture: &Fixture) -> McpClient {
    McpClient::connect(fixture.options(McpHttpAuth::Anonymous))
        .await
        .unwrap()
}

async fn connect_error(options: McpConnectOptions) -> McpError {
    match McpClient::connect(options).await {
        Ok(_) => panic!("unexpected successful connection"),
        Err(err) => err,
    }
}

fn verify_redacted(err: &McpError) {
    assert!(!format!("{err} {err:?}").contains(SECRET));
    assert!(std::error::Error::source(err).is_none());
}

/// Wait for the next message of an open stream.
async fn recv(stream: &mut EventStream) -> Option<EventStreamMessage> {
    tokio::time::timeout(WAIT, stream.recv())
        .await
        .expect("the stream reader hung")
}

async fn recv_event(stream: &mut EventStream, expected: &str) {
    match recv(stream).await {
        Some(EventStreamMessage::Event(item)) => assert_eq!(item.event_id, expected),
        other => panic!("expected event {expected}, got {other:?}"),
    }
}

fn end_reason(message: Option<EventStreamMessage>) -> EventStreamEndReason {
    match message {
        Some(EventStreamMessage::Ended { reason }) => reason,
        other => panic!("expected Ended, got {other:?}"),
    }
}

fn event_params(id: &str) -> Value {
    json!({"eventId": id, "name": "reading", "data": {"value": 7}})
}

/// Open `live:<name>` and confirm it from the test-driven response.
async fn open_live(client: &mut McpClient, fixture: &Fixture, name: &str) -> EventStream {
    open_live_buffered(client, fixture, name, None).await
}

/// Open `live:<name>` with a mailbox of `capacity` frames, or the default.
async fn open_live_buffered(
    client: &mut McpClient,
    fixture: &Fixture,
    name: &str,
    capacity: Option<usize>,
) -> EventStream {
    let mut params = StreamEventsParams::new(format!("live:{name}"));
    if let Some(capacity) = capacity {
        params = params.with_buffer_capacity(capacity);
    }
    let (stream, ()) = tokio::join!(client.open_event_stream(params), async {
        let id = fixture.subscription(name).await;
        assert!(
            fixture
                .live_notify(
                    name,
                    &id,
                    "notifications/events/active",
                    json!({"heartbeatMs": 50})
                )
                .await
        );
    });
    let mut stream = stream.expect("opening the stream failed");
    assert!(
        matches!(
            recv(&mut stream).await,
            Some(EventStreamMessage::Active { .. })
        ),
        "expected the active confirmation"
    );
    stream
}

/// Assert that the client released the response of `live:<name>`.
async fn expect_released(fixture: &Fixture, name: &str) {
    let probe = json!({"jsonrpc": "2.0", "method": "notifications/events/heartbeat", "params": {}});
    tokio::time::timeout(WAIT, async {
        while fixture.live_frame(name, &probe).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the client never released the stream's response");
}

#[tokio::test]
async fn reuses_session_and_does_not_send_unsupported_events() {
    let fixture = Fixture::start(Behavior::default());
    let mut client = connect(&fixture).await;
    let discovery = client.discover().await.unwrap();
    assert_eq!(discovery.protocol_version, "2025-11-25");
    assert_eq!(discovery.server_info.unwrap().name, "embedded-http");
    assert!(discovery.capabilities.tools);
    assert!(!discovery.capabilities.events);
    assert!(matches!(
        client.list_events_page(ListEventsParams::default()).await,
        Err(McpError::UnsupportedCapability)
    ));
    assert!(matches!(
        client
            .poll_events_once(PollEventsParams::new("reading"))
            .await,
        Err(McpError::UnsupportedCapability)
    ));
    let tools = client.list_tools().await.unwrap();
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["one", "two"]
    );
    client.close().await.unwrap();
    assert_eq!(
        fixture.methods(),
        [
            "server/discover",
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/list",
            "DELETE",
        ]
    );
}

#[tokio::test]
async fn stateless_events_use_opaque_cursors_and_poll_once() {
    let fixture = Fixture::start(Behavior {
        modern: true,
        events: true,
        ..Behavior::default()
    });
    let mut client = connect(&fixture).await;
    assert!(client.discover().await.unwrap().capabilities.events);
    let first = client
        .list_events_page(ListEventsParams::default())
        .await
        .unwrap();
    assert_eq!(first.next_cursor.as_deref(), Some("page+/="));
    assert_eq!(fixture.methods(), ["server/discover", "events/list"]);
    let next = client
        .list_events_page(ListEventsParams {
            cursor: first.next_cursor,
        })
        .await
        .unwrap();
    assert_eq!(next.events[0].name, "reading");
    let mut poll = PollEventsParams::new("reading");
    poll.cursor = Some("opaque+/=".into());
    let result = client.poll_events_once(poll).await.unwrap();
    assert_eq!(result.events[0].data, json!({"value": 4}));
    assert_eq!(result.cursor.as_deref(), Some("next+/="));
    assert!(result.has_more);
    assert_eq!(result.next_poll_ms, Some(123));
    let err = client
        .poll_events_once(PollEventsParams::new("reading"))
        .await
        .unwrap_err();
    assert!(matches!(err, McpError::Remote(_)));
    assert_eq!(err.json_rpc_code(), Some(-32026));
    assert_eq!(err.http_status(), Some(200));
    assert_eq!(err.remote_category(&["CURSOR_EXPIRED"]), None);
    verify_redacted(&err);
    client.close().await.unwrap();
    assert_eq!(
        fixture.methods(),
        [
            "server/discover",
            "events/list",
            "events/list",
            "events/poll",
            "events/poll"
        ]
    );
}

#[tokio::test]
async fn failed_handshake_timeout_disconnect_and_delete_fallback() {
    let non_mcp = Fixture::start(Behavior {
        non_mcp: true,
        ..Behavior::default()
    });
    let err = connect_error(non_mcp.options(McpHttpAuth::Anonymous)).await;
    assert_eq!(
        err,
        McpError::Protocol {
            json_rpc_code: None,
            message: None
        }
    );
    verify_redacted(&err);
    let slow = Fixture::start(Behavior {
        connect_delay: true,
        ..Behavior::default()
    });
    let mut options = slow.options(McpHttpAuth::Anonymous);
    options.timeouts.connect = Duration::from_millis(100);
    assert_eq!(connect_error(options).await, McpError::Timeout);
    let expired = Fixture::start(Behavior {
        expired: true,
        delete_status: Some(405),
        ..Behavior::default()
    });
    let mut client = connect(&expired).await;
    let err = client.list_tools().await.unwrap_err();
    assert!(matches!(err, McpError::Remote(_)));
    assert!(err.is_disconnected());
    assert_eq!(err.http_status(), Some(404));
    assert_eq!(err.json_rpc_code(), None);
    verify_redacted(&err);
    assert_eq!(
        client.list_tools().await.unwrap_err(),
        McpError::Disconnected
    );
    client.close().await.unwrap();
    assert_eq!(
        expired.methods(),
        [
            "server/discover",
            "initialize",
            "notifications/initialized",
            "tools/list",
            "DELETE"
        ]
    );
}

#[tokio::test]
async fn deadlines_cover_all_catalog_pages_and_http_close() {
    let fixture = Fixture::start(Behavior {
        timeout_catalog: true,
        delete_delay: true,
        ..Behavior::default()
    });
    let mut options = fixture.options(McpHttpAuth::Anonymous);
    options.timeouts.request = Duration::from_millis(450);
    options.timeouts.close = Duration::from_millis(100);
    let mut client = McpClient::connect(options).await.unwrap();
    assert_eq!(client.list_tools().await.unwrap_err(), McpError::Timeout);
    assert_eq!(
        client.list_tools().await.unwrap_err(),
        McpError::Disconnected
    );
    assert_eq!(client.close().await.unwrap_err(), McpError::Timeout);
    assert_eq!(
        fixture.methods(),
        [
            "server/discover",
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/list",
            "DELETE"
        ]
    );
}

fn write_bearer_credentials() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let credentials = json!({
        "version": 1,
        "credentials": {
            "fixture": {
                "auth_type": "bearer",
                "secret_source": {"kind": "literal", "value": SECRET}
            }
        }
    });
    std::fs::write(dir.path().join("credentials.json"), credentials.to_string()).unwrap();
    dir
}

#[tokio::test]
#[serial]
async fn explicit_profile_auth_is_sent_upfront_and_rejections_are_not_retried() {
    let credentials = write_bearer_credentials();
    std::env::set_var(
        "UXC_CREDENTIALS_FILE",
        credentials.path().join("credentials.json"),
    );

    let fixture = Fixture::start(Behavior {
        modern: true,
        events: true,
        authenticated: true,
        ..Behavior::default()
    });
    let mut client = McpClient::connect(fixture.options(McpHttpAuth::Profile("fixture".into())))
        .await
        .unwrap();
    assert_eq!(
        client.discover().await.unwrap().protocol_version,
        "2026-07-28"
    );

    // Rejected credentials surface as an auth error with no refresh or replay.
    let rejecting = Fixture::start(Behavior {
        modern: true,
        events: true,
        reject_poll: true,
        ..Behavior::default()
    });
    let mut rejected =
        McpClient::connect(rejecting.options(McpHttpAuth::Profile("fixture".into())))
            .await
            .unwrap();
    let err = rejected
        .poll_events_once(PollEventsParams::new("reading"))
        .await
        .unwrap_err();
    assert!(matches!(err, McpError::Remote(_)));
    assert!(err.is_authentication());
    assert_eq!(err.http_status(), Some(401));
    assert_eq!(err.json_rpc_code(), None);
    verify_redacted(&err);
    let methods = rejecting.methods();
    assert_eq!(
        methods
            .iter()
            .filter(|method| method.as_str() == "events/poll")
            .count(),
        1
    );

    client.close().await.unwrap();
    rejected.close().await.unwrap();
    std::env::remove_var("UXC_CREDENTIALS_FILE");
}

#[tokio::test]
#[serial]
async fn managed_credentials_never_touch_the_uxc_store() {
    let home = tempfile::tempdir().unwrap();
    let previous_home = std::env::var_os("HOME");
    std::env::set_var("HOME", home.path());
    std::env::remove_var("UXC_CREDENTIALS_FILE");

    let fixture = Fixture::start(Behavior {
        modern: true,
        events: true,
        authenticated: true,
        ..Behavior::default()
    });
    let mut client = McpClient::connect(
        fixture.options(McpHttpAuth::Managed(ManagedCredentials::bearer(SECRET))),
    )
    .await
    .unwrap();
    assert_eq!(
        client.discover().await.unwrap().protocol_version,
        "2026-07-28"
    );
    client.close().await.unwrap();

    assert!(!home.path().join(".uxc").exists());
    if let Some(previous_home) = previous_home {
        std::env::set_var("HOME", previous_home);
    } else {
        std::env::remove_var("HOME");
    }
}

#[tokio::test]
async fn call_tool_executes_and_returns_redacted_result() {
    let fixture = Fixture::start(Behavior {
        modern: true,
        ..Behavior::default()
    });
    let mut client = connect(&fixture).await;
    let result = client
        .call_tool("one", Some(json!({"left": 1, "right": 1})))
        .await
        .unwrap();
    assert!(!result.is_error);
    assert_eq!(result.content, vec![json!({"type": "text", "text": "ok"})]);
    assert_eq!(result.structured_content, Some(json!({"sum": 2})));
    assert_eq!(result.request_state.as_deref(), Some("opaque-state"));
    assert_eq!(result.meta, Some(json!({"subject": "fixture"})));
    // The session stays usable for a second call within its own budget.
    let second = client.call_tool("two", None).await.unwrap();
    assert!(second.is_error);
    assert_eq!(
        second.content,
        vec![json!({"type": "text", "text": "boom"})]
    );
    assert!(second.structured_content.is_none());
    client.close().await.unwrap();
    assert!(fixture.methods().contains(&"tools/call".to_string()));
}

#[tokio::test]
async fn modern_strict_session_captures_and_forwards_session_id() {
    let fixture = Fixture::start(Behavior {
        modern: true,
        strict_session: true,
        ..Behavior::default()
    });

    // The same strict-session fixture rejects requests with missing or wrong session headers.
    let raw_client = reqwest::Client::new();
    let list_body = json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "tools/list",
        "params": {
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28"
            }
        }
    });
    let missing = raw_client
        .post(&fixture.url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/list")
        .json(&list_body)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);

    let wrong = raw_client
        .post(&fixture.url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/list")
        .header("Mcp-Session-Id", "wrong-session")
        .json(&list_body)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), reqwest::StatusCode::NOT_FOUND);

    let mut client = connect(&fixture).await;
    let discovery = client.discover().await.unwrap();
    assert_eq!(discovery.protocol_version, "2026-07-28");
    let tools = client.list_tools().await.unwrap();
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["one", "two"]
    );
    let result = client
        .call_tool("one", Some(json!({"left": 1, "right": 1})))
        .await
        .unwrap();
    assert!(!result.is_error);
    assert_eq!(result.content, vec![json!({"type": "text", "text": "ok"})]);
    client.close().await.unwrap();
    assert_eq!(
        fixture.methods(),
        [
            "tools/list",
            "tools/list",
            "server/discover",
            "tools/list",
            "tools/list",
            "tools/call",
            "DELETE",
        ]
    );
}

#[tokio::test]
async fn poll_events_accepts_absent_checkpoints_and_redacts_invalid_cursor() {
    let fixture = Fixture::start(Behavior {
        modern: true,
        events: true,
        ..Behavior::default()
    });
    let mut client = connect(&fixture).await;
    for page in ["missing", "null", "invalid"] {
        let mut poll = PollEventsParams::new("reading");
        poll.arguments.insert("fixturePage".into(), json!(page));
        let result = client.poll_events_once(poll).await;
        if page == "invalid" {
            let err = result.unwrap_err();
            assert_eq!(err, McpError::PollCursorType { actual: "object" });
            assert_eq!(
                err.to_string(),
                "events/poll.cursor: expected string or null, got object"
            );
            verify_redacted(&err);
        } else {
            let result = result.unwrap();
            assert!(result.events.is_empty());
            assert_eq!(result.cursor, None);
        }
    }
    client.close().await.unwrap();
}

#[tokio::test]
async fn poll_events_preserves_server_event_meta() {
    let fixture = Fixture::start(Behavior {
        modern: true,
        events: true,
        ..Behavior::default()
    });
    let mut client = connect(&fixture).await;
    let mut poll = PollEventsParams::new("reading");
    poll.cursor = Some("opaque+/=".into());
    let result = client.poll_events_once(poll).await.unwrap();
    let item = &result.events[0];
    assert_eq!(item.data, json!({"value": 4}));
    assert_eq!(item.entity_key.as_deref(), Some("example:comment:42"));
    assert_eq!(
        item.operation_key.as_deref(),
        Some("example:comment:42:created")
    );
    assert_eq!(
        item._meta.as_ref(),
        Some(&json!({"groupKey": "reading", "summary": "value changed"}))
    );
    let wire = serde_json::to_value(item).unwrap();
    assert_eq!(wire["entityKey"], "example:comment:42");
    assert_eq!(wire["operationKey"], "example:comment:42:created");
    client.close().await.unwrap();
}

#[tokio::test]
async fn event_stream_delivers_active_event_heartbeat_and_termination() {
    let fixture = Fixture::start(Behavior {
        modern: true,
        events: true,
        ..Behavior::default()
    });
    let mut client = connect(&fixture).await;
    let mut stream = client
        .open_event_stream(StreamEventsParams::new("reading"))
        .await
        .unwrap();

    let active = stream.recv().await.unwrap();
    assert!(matches!(
        &active,
        EventStreamMessage::Active {
            heartbeat_ms: Some(50),
            truncated: false,
            ..
        }
    ));
    let event = stream.recv().await.unwrap();
    match event {
        EventStreamMessage::Event(item) => {
            assert_eq!(item.event_id, "reading-9");
            assert_eq!(item.data, json!({"value": 7}));
            assert_eq!(item.entity_key.as_deref(), Some("example:comment:42"));
            assert_eq!(
                item.operation_key.as_deref(),
                Some("example:comment:42:created")
            );
            let wire = serde_json::to_value(&item).unwrap();
            assert_eq!(wire["entityKey"], "example:comment:42");
            assert_eq!(wire["operationKey"], "example:comment:42:created");
        }
        other => panic!("expected Event, got {other:?}"),
    }
    let heartbeat = stream.recv().await.unwrap();
    assert!(matches!(
        heartbeat,
        EventStreamMessage::Heartbeat { ref cursor } if cursor.as_deref() == Some("stream-2")
    ));
    let terminated = stream.recv().await.unwrap();
    assert!(matches!(terminated, EventStreamMessage::Terminated));
    // The final JSON-RPC response closed the stream; no further messages.
    assert!(stream.recv().await.is_none());
    assert_eq!(stream.latest_cursor(), Some("stream-2"));
    client.close().await.unwrap();
}

#[tokio::test]
async fn event_stream_rejects_servers_without_events_extension() {
    let fixture = Fixture::start(Behavior {
        modern: true,
        ..Behavior::default()
    });
    let mut client = connect(&fixture).await;
    let err = client
        .open_event_stream(StreamEventsParams::new("reading"))
        .await
        .unwrap_err();
    assert_eq!(err, McpError::UnsupportedCapability);
    client.close().await.unwrap();
}

#[tokio::test]
async fn live_event_streams_on_one_client_route_by_subscription_and_cancel_alone() {
    let fixture = Fixture::start(Behavior {
        modern: true,
        events: true,
        ..Behavior::default()
    });
    let mut client = connect(&fixture).await;
    let mut first = open_live(&mut client, &fixture, "first").await;
    let mut second = open_live(&mut client, &fixture, "second").await;
    let (first_id, second_id) = (
        fixture.subscription("first").await,
        fixture.subscription("second").await,
    );

    // Each response carries its own subscription's traffic.
    assert!(
        fixture
            .live_notify("first", &first_id, EVENT, event_params("a-1"))
            .await
    );
    assert!(
        fixture
            .live_notify("second", &second_id, EVENT, event_params("b-1"))
            .await
    );
    recv_event(&mut first, "a-1").await;
    recv_event(&mut second, "b-1").await;

    // A frame that arrives on the wrong response still reaches the stream
    // that owns its subscription id.
    assert!(
        fixture
            .live_notify("first", &second_id, EVENT, event_params("b-2"))
            .await
    );
    recv_event(&mut second, "b-2").await;

    // An events notification without a live subscription is dropped and
    // counted. Other notifications are not events traffic: they count as
    // neither routed nor dropped.
    assert!(
        fixture
            .live_notify("first", &json!("unknown"), EVENT, event_params("orphan"))
            .await
    );
    assert!(
        fixture
            .live_frame(
                "first",
                &json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/tools/list_changed",
                    "params": {}
                })
            )
            .await
    );
    // The reader handles one response in order, so a later event proves both
    // frames above were already classified.
    assert!(
        fixture
            .live_notify("first", &first_id, EVENT, event_params("a-2"))
            .await
    );
    recv_event(&mut first, "a-2").await;
    assert_eq!(client.dropped_event_notifications(), 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(150), first.recv())
            .await
            .is_err()
    );

    // Closing the first stream releases only its response.
    first.close();
    expect_released(&fixture, "first").await;
    assert!(
        fixture
            .live_notify("second", &second_id, EVENT, event_params("b-3"))
            .await
    );
    recv_event(&mut second, "b-3").await;

    // The final `events/stream` response ends the stream normally.
    assert!(
        fixture
            .live_frame(
                "second",
                &json!({"jsonrpc": "2.0", "id": second_id, "result": {}})
            )
            .await
    );
    assert!(matches!(
        recv(&mut second).await,
        Some(EventStreamMessage::Terminated)
    ));
    assert!(recv(&mut second).await.is_none());
    client.close().await.unwrap();
}

#[tokio::test]
async fn a_terminated_notification_ends_only_its_own_stream_and_releases_its_response() {
    let fixture = Fixture::start(Behavior {
        modern: true,
        events: true,
        ..Behavior::default()
    });
    let mut client = connect(&fixture).await;
    let mut first = open_live(&mut client, &fixture, "first").await;
    let mut second = open_live(&mut client, &fixture, "second").await;
    let (first_id, second_id) = (
        fixture.subscription("first").await,
        fixture.subscription("second").await,
    );

    // The frame buffered before the termination is delivered first.
    assert!(
        fixture
            .live_notify("first", &first_id, EVENT, event_params("a-1"))
            .await
    );
    assert!(
        fixture
            .live_notify(
                "first",
                &first_id,
                "notifications/events/terminated",
                json!({})
            )
            .await
    );
    recv_event(&mut first, "a-1").await;
    assert!(matches!(
        recv(&mut first).await,
        Some(EventStreamMessage::Terminated)
    ));
    assert!(recv(&mut first).await.is_none());

    // The reader stopped at the termination instead of waiting for a final
    // result, so the response is released without a cancellation.
    expect_released(&fixture, "first").await;
    first.close();

    // The other stream keeps working until its own close.
    assert!(
        fixture
            .live_notify("second", &second_id, EVENT, event_params("b-1"))
            .await
    );
    recv_event(&mut second, "b-1").await;
    second.close();
    expect_released(&fixture, "second").await;
    client.close().await.unwrap();
}

#[tokio::test]
async fn a_slow_stream_overflows_on_its_own_and_releases_its_response() {
    let fixture = Fixture::start(Behavior {
        modern: true,
        events: true,
        ..Behavior::default()
    });
    let mut client = connect(&fixture).await;
    let mut slow = open_live_buffered(&mut client, &fixture, "slow", Some(1)).await;
    let mut other = open_live(&mut client, &fixture, "other").await;
    let (slow_id, other_id) = (
        fixture.subscription("slow").await,
        fixture.subscription("other").await,
    );

    // Nobody reads `slow`: the second event overflows its mailbox of one.
    // Both arrive in one write, so the client routes them back to back. Read
    // in between, `s-1` would leave room for `s-2`: a consumer that keeps up
    // does not overflow.
    assert!(
        fixture
            .live_notify_each(
                "slow",
                &slow_id,
                EVENT,
                &[event_params("s-1"), event_params("s-2")]
            )
            .await
    );
    assert!(
        fixture
            .live_notify("other", &other_id, EVENT, event_params("o-1"))
            .await
    );

    recv_event(&mut slow, "s-1").await;
    assert_eq!(
        end_reason(recv(&mut slow).await),
        EventStreamEndReason::Overflow
    );
    assert!(recv(&mut slow).await.is_none());
    // The overflow released only the overflowed response.
    expect_released(&fixture, "slow").await;
    recv_event(&mut other, "o-1").await;
    assert_eq!(client.dropped_event_notifications(), 0);

    other.close();
    client.close().await.unwrap();
}

#[tokio::test]
async fn a_response_that_ends_without_a_final_result_disconnects_and_client_close_ends_live_streams(
) {
    let fixture = Fixture::start(Behavior {
        modern: true,
        events: true,
        ..Behavior::default()
    });
    let mut client = connect(&fixture).await;
    let mut ended = open_live(&mut client, &fixture, "ended").await;
    let mut live = open_live(&mut client, &fixture, "live").await;

    // The server dropped the response without a final `events/stream` result.
    fixture.live_disconnect("ended");
    assert_eq!(
        end_reason(recv(&mut ended).await),
        EventStreamEndReason::Disconnected
    );
    assert!(recv(&mut ended).await.is_none());

    client.close().await.unwrap();
    assert_eq!(
        end_reason(recv(&mut live).await),
        EventStreamEndReason::Disconnected
    );
    assert!(recv(&mut live).await.is_none());
}

#[tokio::test]
async fn call_tool_rejects_empty_name_without_sending_a_request() {
    let fixture = Fixture::start(Behavior {
        modern: true,
        ..Behavior::default()
    });
    let mut client = connect(&fixture).await;
    let err = client.call_tool("", None).await.unwrap_err();
    assert_eq!(err, McpError::Configuration);
    verify_redacted(&err);
    // No request was sent, so the session remains usable.
    client.call_tool("one", None).await.unwrap();
    client.close().await.unwrap();
}

#[tokio::test]
async fn root_mcp_wrapper_forwards_exclusive_resolve_collect_gap_and_structured_error() {
    let fixture = Fixture::start(Behavior {
        modern: true,
        events: true,
        ..Behavior::default()
    });
    let mut client = connect(&fixture).await;
    let page = client
        .list_events_page(ListEventsParams {
            cursor: Some("page+/=".into()),
        })
        .await
        .unwrap();
    let decl = page.events[0].consumption_declaration().unwrap().unwrap();
    assert_eq!(decl.mode, EventConsumptionMode::ExclusiveSingleConsumer);
    assert_eq!(decl.recovery, Some(EventRecoveryMode::Offset));

    let resolved = client
        .resolve_event(ResolveEventParams::new("reading"))
        .await
        .unwrap();
    assert_eq!(resolved.stream.stream_id, "updates");

    let collected = client
        .collect_events_once(CollectEventsParams::new("updates"))
        .await
        .unwrap();
    assert_eq!(collected.cursor.as_deref(), Some(""));
    assert_eq!(
        collected.gap.as_ref().map(|g| g.kind),
        Some(EventGapKind::LiveDisconnect)
    );

    let err = client
        .collect_events_once(CollectEventsParams::new("conflict"))
        .await
        .unwrap_err();
    verify_redacted(&err);
    let structured = err.structured_remote_error().unwrap();
    assert_eq!(
        structured.code(&["GET_UPDATES_CONFLICT"]),
        Some("GET_UPDATES_CONFLICT")
    );
    assert_eq!(structured.scope, McpRemoteErrorScope::Host);
    assert_eq!(structured.retry_after_ms, Some(2000));
    client.close().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
#[serial]
async fn root_mcp_wrapper_forwards_clean_stdio_env_mode() {
    let saved_sentinel = std::env::var_os("UXC_ROOT_WRAPPER_SENTINEL");
    std::env::set_var("UXC_ROOT_WRAPPER_SENTINEL", "parent-only-secret");

    let script = r#"
        IFS= read -r request || exit 1
        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"supportedVersions":["2026-07-28"],"capabilities":{"tools":{}},"serverInfo":{"name":"clean-wrapper-fixture","version":"1"}}}'
        IFS= read -r request || exit 1
        printf '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"sentinel=%s;declared=%s;tmpdir=%s"}]}}\n' "${UXC_ROOT_WRAPPER_SENTINEL:-}" "${DECLARED_KEY:-}" "${TMPDIR:-}"
        while IFS= read -r request; do :; done
    "#;
    let controlled_tmp = tempfile::tempdir().unwrap();
    let controlled_tmp_str = controlled_tmp.path().to_str().unwrap().to_string();
    let options = McpConnectOptions::new(McpEndpoint::Stdio {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), script.into(), "clean-wrapper-fixture".into()],
        env_overrides: [
            ("DECLARED_KEY".into(), "declared-value".into()),
            ("TMPDIR".into(), controlled_tmp_str.clone()),
        ]
        .into(),
    })
    .with_stdio_env(StdioEnvMode::Clean);

    let connect_result = McpClient::connect(options).await;

    match saved_sentinel {
        Some(value) => std::env::set_var("UXC_ROOT_WRAPPER_SENTINEL", value),
        None => std::env::remove_var("UXC_ROOT_WRAPPER_SENTINEL"),
    }

    let mut client = connect_result.unwrap();
    let result = client.call_tool("check_env", None).await.unwrap();
    client.close().await.unwrap();

    let text = result.content[0]["text"].as_str().unwrap();
    assert_eq!(
        text,
        format!("sentinel=;declared=declared-value;tmpdir={controlled_tmp_str}")
    );
}
