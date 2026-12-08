use mockito::{Matcher, Server};
use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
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
    let error = client.list_tools().await.unwrap_err();
    assert!(matches!(error, McpError::Authentication));
    assert_eq!(error.http_status(), None);
    *host.0.lock().unwrap() = Some("rejected");
    let error = client.list_tools().await.unwrap_err();
    assert!(error.is_authentication());
    assert_eq!(error.http_status(), Some(401));
    client.close().await.unwrap();

    handshake.assert_async().await;
    list.assert_async().await;
    rejected.assert_async().await;
    leaked.assert_async().await;
}

struct RefreshingHost {
    replacement: Result<Option<ManagedCredentials>, &'static str>,
    reads: AtomicUsize,
    refreshes: AtomicUsize,
}

#[async_trait::async_trait]
impl CredentialProvider for RefreshingHost {
    async fn credentials(&self) -> Result<ManagedCredentials, CredentialError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        Ok(ManagedCredentials::bearer("rejected"))
    }

    async fn refresh_after_unauthorized(
        &self,
        rejected: &ManagedCredentials,
    ) -> Result<Option<ManagedCredentials>, CredentialError> {
        self.refreshes.fetch_add(1, Ordering::Relaxed);
        assert!(rejected.token.as_deref() == Some("rejected"));
        self.replacement.clone().map_err(CredentialError::from)
    }

    async fn on_refresh(&self, _: &ManagedCredentials) -> Result<(), CredentialError> {
        panic!("host-owned rotation is not a client-initiated profile refresh");
    }
}

#[tokio::test]
async fn provider_can_replace_rejected_credentials_for_one_mcp_replay() {
    let changed = || Ok(Some(ManagedCredentials::bearer("replacement")));
    for (status, replacement, retry_status) in [
        (401, changed(), Some(200)),
        (401, changed(), Some(401)),
        (401, Ok(None), None),
        (401, Err("private provider diagnostic"), None),
        (401, Ok(Some(ManagedCredentials::bearer("rejected"))), None),
        (401, Ok(Some(ManagedCredentials::default())), None),
        (403, changed(), None),
    ] {
        let mut server = Server::new_async().await;
        let handshake = server
            .mock("POST", "/")
            .match_header("mcp-method", "server/discover")
            .match_header("authorization", "Bearer rejected")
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
        // Check that the retry keeps the original JSON-RPC request ID.
        let body = Matcher::PartialJson(json!({"id": 2, "method": "tools/list"}));
        let first = server
            .mock("POST", "/")
            .match_header("mcp-method", "tools/list")
            .match_header("authorization", "Bearer rejected")
            .match_body(body.clone())
            .with_status(status)
            .expect(1)
            .create_async()
            .await;
        let retry = server
            .mock("POST", "/")
            .match_header("mcp-method", "tools/list")
            .match_header("authorization", "Bearer replacement")
            .match_body(body)
            .with_status(retry_status.unwrap_or(200))
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}"#)
            .expect(usize::from(retry_status.is_some()))
            .create_async()
            .await;
        let provider = Arc::new(RefreshingHost {
            replacement,
            reads: AtomicUsize::new(0),
            refreshes: AtomicUsize::new(0),
        });
        let mut client = McpClient::connect(McpConnectOptions::new(McpEndpoint::StreamableHttp {
            url: server.url(),
            auth: McpHttpAuth::Managed(
                ManagedCredentials::default().with_shared_provider(provider.clone()),
            ),
        }))
        .await
        .unwrap();
        let result = client.list_tools().await;
        if retry_status == Some(200) {
            assert!(result.unwrap().is_empty());
        } else {
            let error = result.unwrap_err();
            assert!(error.is_authentication());
            assert_eq!(
                error.http_status(),
                Some(retry_status.unwrap_or(status) as u16)
            );
            assert_eq!(error.json_rpc_code(), None);
        }
        client.close().await.unwrap();

        assert_eq!(provider.reads.load(Ordering::Relaxed), 2);
        assert_eq!(
            provider.refreshes.load(Ordering::Relaxed),
            usize::from(status == 401)
        );
        handshake.assert_async().await;
        first.assert_async().await;
        retry.assert_async().await;
    }
}
