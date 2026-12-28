//! A Modern `server/discover` rejection must fall back to the Legacy handshake
//! whenever its HTTP status is in the fallback set, even when the rejection
//! carries a JSON-RPC error body instead of plain text.

use mockito::{Matcher, Mock, Server};
use serde_json::{json, Value};
use uxc_mcp::{McpClient, McpConnectOptions, McpEndpoint, McpHttpAuth};

const MODERN_VERSION: &str = "2026-07-28";
const LEGACY_VERSION: &str = "2025-11-25";

async fn connect(url: &str) -> Result<McpClient, uxc_mcp::McpError> {
    McpClient::connect(McpConnectOptions::new(McpEndpoint::StreamableHttp {
        url: url.to_owned(),
        auth: McpHttpAuth::Anonymous,
    }))
    .await
}

fn jsonrpc_error(id: Value, code: i64) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": format!("fixture rejection {code}") }
    })
    .to_string()
}

async fn discover_mock(server: &mut Server, status: usize, body: String) -> Mock {
    server
        .mock("POST", "/")
        .match_header("mcp-protocol-version", MODERN_VERSION)
        .match_header("mcp-method", "server/discover")
        .match_header("mcp-session-id", Matcher::Missing)
        .with_status(status)
        .with_header("content-type", "application/json")
        .with_body(body)
        // Exactly one probe: no retry loop on failure.
        .expect(1)
        .create_async()
        .await
}

/// Legacy `initialize` and `notifications/initialized`, each required
/// `legacy_requests` times, so a missing or repeated fallback fails the test.
async fn legacy_handshake_mocks(server: &mut Server, legacy_requests: usize) -> (Mock, Mock) {
    let initialize = server
        .mock("POST", "/")
        .match_body(Matcher::PartialJson(json!({"method": "initialize"})))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {
                    "protocolVersion": LEGACY_VERSION,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "legacy", "version": "1"}
                }
            })
            .to_string(),
        )
        .expect(legacy_requests)
        .create_async()
        .await;
    let initialized = server
        .mock("POST", "/")
        .match_body(Matcher::PartialJson(
            json!({"method": "notifications/initialized"}),
        ))
        .with_status(202)
        .expect(legacy_requests)
        .create_async()
        .await;
    (initialize, initialized)
}

async fn assert_falls_back_to_legacy(status: u16, body: String) {
    let mut server = Server::new_async().await;
    // Registered first so it takes the only `server/discover` request.
    let discover = discover_mock(&mut server, status.into(), body).await;
    let (initialize, initialized) = legacy_handshake_mocks(&mut server, 1).await;

    let mut client = connect(&server.url()).await.unwrap();
    assert_eq!(
        client.discover().await.unwrap().protocol_version,
        LEGACY_VERSION,
        "status {status}"
    );

    discover.assert_async().await;
    initialize.assert_async().await;
    initialized.assert_async().await;
}

async fn assert_rejected_without_fallback(status: u16, body: String) {
    let mut server = Server::new_async().await;
    let discover = discover_mock(&mut server, status.into(), body).await;
    let (initialize, initialized) = legacy_handshake_mocks(&mut server, 0).await;

    if connect(&server.url()).await.is_ok() {
        panic!("status {status} must not connect");
    }

    discover.assert_async().await;
    initialize.assert_async().await;
    initialized.assert_async().await;
}

#[tokio::test]
async fn discover_400_jsonrpc_error_falls_back_once_to_legacy_handshake() {
    // Readwise shape: the error id does not match the request id.
    assert_falls_back_to_legacy(400, jsonrpc_error(json!("server-error"), -32600)).await;
    // Matching id: classified as a JSON-RPC error instead of a bare HTTP status.
    assert_falls_back_to_legacy(400, jsonrpc_error(json!(1), -32600)).await;
}

#[tokio::test]
async fn existing_discover_rejections_still_fall_back_to_legacy() {
    for status in [400, 404, 405, 406, 415, 501] {
        assert_falls_back_to_legacy(status, "unsupported method".to_owned()).await;
    }
    assert_falls_back_to_legacy(200, jsonrpc_error(json!(1), -32601)).await;
}

#[tokio::test]
async fn auth_rejections_with_jsonrpc_error_body_do_not_fall_back() {
    for status in [401, 403] {
        assert_rejected_without_fallback(status, jsonrpc_error(json!(1), -32600)).await;
        assert_rejected_without_fallback(status, jsonrpc_error(json!("server-error"), -32600))
            .await;
    }
}

#[tokio::test]
async fn successful_http_jsonrpc_error_does_not_fall_back() {
    assert_rejected_without_fallback(200, jsonrpc_error(json!(1), -32600)).await;
    assert_rejected_without_fallback(500, jsonrpc_error(json!(1), -32600)).await;
}

#[tokio::test]
async fn modern_discover_success_skips_legacy_handshake() {
    let mut server = Server::new_async().await;
    let discover = server
        .mock("POST", "/")
        .match_header("mcp-method", "server/discover")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "supportedVersions": [MODERN_VERSION],
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "modern", "version": "1"}
                }
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let (initialize, initialized) = legacy_handshake_mocks(&mut server, 0).await;

    let mut client = connect(&server.url()).await.unwrap();
    assert_eq!(
        client.discover().await.unwrap().protocol_version,
        MODERN_VERSION
    );

    discover.assert_async().await;
    initialize.assert_async().await;
    initialized.assert_async().await;
}
