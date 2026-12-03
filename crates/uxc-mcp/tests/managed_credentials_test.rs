use mockito::{Matcher, Server};
use serde_json::json;
use std::sync::{Arc, Mutex};
use uxc_mcp::{
    CredentialError, CredentialProvider, ManagedCredentials, McpClient, McpConnectOptions,
    McpEndpoint, McpError, McpHttpAuth,
};

struct HostCredentials(Mutex<Option<&'static str>>);

#[async_trait::async_trait]
impl CredentialProvider for HostCredentials {
    async fn credentials(&self) -> Result<ManagedCredentials, CredentialError> {
        self.0
            .lock()
            .unwrap()
            .map(ManagedCredentials::bearer)
            .ok_or_else(|| CredentialError::from("host-only diagnostic"))
    }

    async fn on_refresh(&self, _: &ManagedCredentials) -> Result<(), CredentialError> {
        panic!("host-owned rotation is not a client-initiated profile refresh");
    }
}

#[tokio::test]
async fn provider_supplies_current_credentials_without_fallback_or_replay() {
    let mut server = Server::new_async().await;
    let handshake = server
        .mock("POST", "/")
        .match_header("mcp-method", "server/discover")
        .match_header("authorization", "Bearer first")
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "jsonrpc": "2.0", "id": 1, "result": {
                    "supportedVersions": ["2026-07-28"],
                    "capabilities": {"tools": {}}
                }
            })
            .to_string(),
        )
        .expect(1)
        .create_async()
        .await;
    let list = server
        .mock("POST", "/")
        .match_header("mcp-method", "tools/list")
        .match_header("authorization", "Bearer rotated")
        .with_header("content-type", "application/json")
        .with_body(r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}"#)
        .expect(1)
        .create_async()
        .await;
    let rejected = server
        .mock("POST", "/")
        .match_header("mcp-method", "tools/list")
        .match_header("authorization", "Bearer rejected")
        .with_status(401)
        .expect(1)
        .create_async()
        .await;
    let leaked = server
        .mock("POST", "/")
        .match_header(
            "authorization",
            Matcher::AnyOf(vec![
                Matcher::Missing,
                Matcher::Exact("Bearer fallback".into()),
            ]),
        )
        .expect(0)
        .create_async()
        .await;

    let host = Arc::new(HostCredentials(Mutex::new(Some("first"))));
    let mut client = McpClient::connect(McpConnectOptions::new(McpEndpoint::StreamableHttp {
        url: server.url(),
        auth: McpHttpAuth::Managed(
            ManagedCredentials::bearer("fallback").with_shared_provider(host.clone()),
        ),
    }))
    .await
    .unwrap();
    *host.0.lock().unwrap() = Some("rotated");
    assert!(client.list_tools().await.unwrap().is_empty());

    *host.0.lock().unwrap() = None;
    assert!(matches!(
        client.list_tools().await,
        Err(McpError::Authentication)
    ));
    *host.0.lock().unwrap() = Some("rejected");
    assert!(matches!(
        client.list_tools().await,
        Err(McpError::Authentication)
    ));
    client.close().await.unwrap();

    handshake.assert_async().await;
    list.assert_async().await;
    rejected.assert_async().await;
    leaked.assert_async().await;
}
