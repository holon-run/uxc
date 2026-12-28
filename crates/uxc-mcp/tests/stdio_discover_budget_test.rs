//! The first stdio `server/discover` probe runs on the configured connect
//! budget, and distinguishes "no answer yet" from "method not supported".

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use uxc_mcp::{McpClient, McpConnectOptions, McpEndpoint, McpTimeouts, StreamEventsParams};

/// An isolated stdio MCP server that understands both handshakes and
/// `events/stream`. Every method it receives is appended to the log at
/// argv[1]; argv[2] is a startup delay in seconds applied before serving.
const DISCOVER_BUDGET_MCP_PY: &str = r#"
import json, sys, time

log_path = sys.argv[1]
startup_delay = float(sys.argv[2])
if startup_delay:
    time.sleep(startup_delay)

capabilities = {"tools": {}, "extensions": {"io.modelcontextprotocol/events": {}}}

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    with open(log_path, "a", encoding="utf-8") as fh:
        fh.write(method + "\n")
    if method == "server/discover":
        reply = {"jsonrpc": "2.0", "id": req_id, "result": {
            "supportedVersions": ["2026-07-28"],
            "capabilities": capabilities,
            "serverInfo": {"name": "slow-modern", "version": "1.0.0"},
        }}
    elif method == "initialize":
        reply = {"jsonrpc": "2.0", "id": req_id, "result": {
            "protocolVersion": "2024-11-05",
            "capabilities": capabilities,
            "serverInfo": {"name": "legacy", "version": "1.0.0"},
        }}
    elif method == "notifications/initialized":
        continue
    elif method == "events/stream":
        reply = {"jsonrpc": "2.0", "method": "notifications/events/active", "params": {
            "cursor": "c1",
            "heartbeatMs": 50,
            "_meta": {"io.modelcontextprotocol/subscriptionId": req_id},
        }}
    else:
        reply = {"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": "Method not found"}}
    sys.stdout.write(json.dumps(reply) + "\n")
    sys.stdout.flush()
"#;

/// An older stdio server: `server/discover` is answered at once with
/// "Method not found", only `initialize` is supported.
const LEGACY_MCP_PY: &str = r#"
import json, sys

log_path = sys.argv[1]

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    with open(log_path, "a", encoding="utf-8") as fh:
        fh.write(method + "\n")
    if method == "initialize":
        reply = {"jsonrpc": "2.0", "id": req_id, "result": {
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "legacy", "version": "1.0.0"},
        }}
    elif method == "notifications/initialized":
        continue
    else:
        reply = {"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": "Method not found"}}
    sys.stdout.write(json.dumps(reply) + "\n")
    sys.stdout.flush()
"#;

fn options(script: &str, log: &Path, startup_delay_secs: u64) -> McpConnectOptions {
    let mut env_overrides = HashMap::new();
    env_overrides.insert("PYTHONUNBUFFERED".to_owned(), "1".to_owned());
    McpConnectOptions::new(McpEndpoint::Stdio {
        program: "python3".to_owned(),
        args: vec![
            "-u".to_owned(),
            "-c".to_owned(),
            script.to_owned(),
            log.display().to_string(),
            startup_delay_secs.to_string(),
        ],
        env_overrides,
    })
    .with_timeouts(McpTimeouts {
        connect: Duration::from_secs(30),
        request: Duration::from_secs(10),
        close: Duration::from_secs(2),
    })
}

fn received_methods(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .expect("server log")
        .lines()
        .map(str::to_owned)
        .collect()
}

/// A modern server that takes 2 seconds to start must not be misclassified
/// as Legacy under a 30 second connect budget, and must receive the
/// `events/stream` request instead of being restarted for `initialize`.
#[tokio::test]
async fn slow_starting_modern_server_stays_modern_and_receives_events_stream() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = dir.path().join("methods.log");
    let mut client = McpClient::connect(options(DISCOVER_BUDGET_MCP_PY, &log, 2))
        .await
        .expect("connect");

    // Opening a stream requires a Modern session that advertises the events
    // extension, so this only succeeds when the probe was not abandoned.
    let stream = client
        .open_event_stream(StreamEventsParams::new("weather.alerts"))
        .await
        .expect("open events/stream");
    stream.close();
    client.close().await.expect("close");

    // One process, one handshake, then the stream request on that session.
    assert_eq!(
        &received_methods(&log)[..2],
        ["server/discover", "events/stream"]
    );
}

/// An explicit "Method not found" is an answer, not a timeout: the client
/// falls back to `initialize` well before the 30 second budget expires.
#[tokio::test]
async fn method_not_found_still_falls_back_to_initialize_quickly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = dir.path().join("methods.log");
    let started = Instant::now();
    let client = McpClient::connect(options(LEGACY_MCP_PY, &log, 0))
        .await
        .expect("connect");
    let elapsed = started.elapsed();
    client.close().await.expect("close");

    assert_eq!(
        received_methods(&log),
        vec!["server/discover", "initialize", "notifications/initialized"]
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "legacy fallback took {elapsed:?}"
    );
}
