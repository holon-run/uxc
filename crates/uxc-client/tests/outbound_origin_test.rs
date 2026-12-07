//! Public API regression tests for opt-in origin binding.

#![cfg(any(feature = "openapi", feature = "graphql", feature = "jsonrpc"))]

use uxc_client::{ClientError, ClientProtocol, UxcClient, UxcClientOptions};

const PROTOCOLS: &[ClientProtocol] = &[
    #[cfg(feature = "openapi")]
    ClientProtocol::OpenApi,
    #[cfg(feature = "graphql")]
    ClientProtocol::GraphQl,
    #[cfg(feature = "jsonrpc")]
    ClientProtocol::JsonRpc,
];

#[test]
fn approved_origin_is_validated_and_compared_with_normalized_effective_port() {
    let options = UxcClientOptions::new(PROTOCOLS[0], "https://api.example.invalid:443/v1");
    assert!(
        UxcClient::new_with_allowed_origin(options.clone(), "https://API.example.invalid/").is_ok()
    );

    for rejected in [
        "http://api.example.invalid",
        "https://api.example.invalid:8443",
        "https://other.example.invalid",
        "https://api.example.invalid/v1",
        "https://api.example.invalid?opaque",
        "https://api.example.invalid#opaque",
        "https://user:opaque@api.example.invalid",
        "file:///example",
    ] {
        let Err(error) = UxcClient::new_with_allowed_origin(options.clone(), rejected) else {
            panic!("accepted invalid or mismatched origin");
        };
        assert!(matches!(error, ClientError::Configuration(_)));
        assert!(!error.to_string().contains("opaque"));
    }
}

#[tokio::test]
async fn origin_bound_discovery_does_not_follow_even_same_origin_redirects() {
    for &protocol in PROTOCOLS {
        let mut server = mockito::Server::new_async().await;
        let (method, options) = match protocol {
            #[cfg(feature = "openapi")]
            ClientProtocol::OpenApi => (
                "GET",
                UxcClientOptions::new(protocol, server.url())
                    .with_schema_url(format!("{}/entry", server.url())),
            ),
            #[cfg(feature = "graphql")]
            ClientProtocol::GraphQl => (
                "POST",
                UxcClientOptions::new(protocol, format!("{}/entry", server.url())),
            ),
            #[cfg(feature = "jsonrpc")]
            ClientProtocol::JsonRpc => (
                "POST",
                UxcClientOptions::new(protocol, format!("{}/entry", server.url())),
            ),
        };
        let entry = server
            .mock(method, "/entry")
            .with_status(307)
            .with_header("location", "/next?opaque-location")
            .with_body("opaque-body")
            .expect(1)
            .create_async()
            .await;
        let next = server
            .mock(method, "/next?opaque-location")
            .expect(0)
            .create_async()
            .await;

        let client = UxcClient::new_with_allowed_origin(options, &server.url()).unwrap();
        let error = client.discover().await.unwrap_err();
        let ClientError::Upstream { status, message } = error else {
            panic!("unexpected discovery error: {error}");
        };
        assert_eq!(status, Some(307));
        assert_eq!(message, "HTTP redirect blocked in origin-bound mode");
        entry.assert_async().await;
        next.assert_async().await;
    }
}

#[cfg(any(feature = "openapi", feature = "jsonrpc"))]
#[tokio::test]
async fn explicit_remote_schema_must_use_the_approved_origin() {
    for &protocol in PROTOCOLS {
        #[cfg(feature = "graphql")]
        if protocol == ClientProtocol::GraphQl {
            continue;
        }
        let origin = "https://api.example.invalid";
        let options = UxcClientOptions::new(protocol, origin)
            .with_schema_url("https://schema.example.invalid/document?opaque");
        let client = UxcClient::new_with_allowed_origin(options, origin).unwrap();
        assert_origin_rejection(client.discover().await.unwrap_err());
    }
}

#[cfg(any(feature = "openapi", feature = "jsonrpc"))]
fn assert_origin_rejection(error: ClientError) {
    let ClientError::Upstream { status, message } = error else {
        panic!("unexpected outbound error: {error}");
    };
    assert_eq!(status, None);
    assert_eq!(message, "request URL is outside the approved HTTP origin");
}

#[cfg(feature = "openapi")]
#[tokio::test]
async fn default_client_still_follows_an_ordinary_same_origin_redirect() {
    let mut server = mockito::Server::new_async().await;
    let entry = server
        .mock("GET", "/entry")
        .with_status(302)
        .with_header("location", "/openapi.json")
        .expect(2)
        .create_async()
        .await;
    let schema = server
        .mock("GET", "/openapi.json")
        .with_body(r#"{"openapi":"3.0.0","info":{"title":"Health"},"paths":{}}"#)
        .expect(2)
        .create_async()
        .await;
    let options = UxcClientOptions::new(ClientProtocol::OpenApi, server.url())
        .with_schema_url(format!("{}/entry", server.url()));
    let client = UxcClient::new(options).unwrap();
    assert_eq!(
        client.discover().await.unwrap().title.as_deref(),
        Some("Health")
    );
    entry.assert_async().await;
    schema.assert_async().await;
}

#[cfg(feature = "openapi")]
#[tokio::test]
async fn origin_bound_invocation_rejects_an_explicit_host_header() {
    let mut server = mockito::Server::new_async().await;
    let _schema = server
        .mock("GET", "/openapi.json")
        .with_body(
            r#"{"openapi":"3.0.0","paths":{"/health":{"get":{"responses":{"200":{"description":"ok"}}}}}}"#,
        )
        .create_async()
        .await;
    let operation = server.mock("GET", "/health").expect(0).create_async().await;
    let options = UxcClientOptions::new(ClientProtocol::OpenApi, server.url())
        .with_schema_url(format!("{}/openapi.json", server.url()))
        .with_request_headers([("Host".to_string(), "api.example.invalid".to_string())].into());
    let client = UxcClient::new_with_allowed_origin(options, &server.url()).unwrap();

    let error = client
        .invoke("get:/health", serde_json::json!({}))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ClientError::Upstream { status: None, message }
            if message == "overriding the Host header is not allowed in origin-bound mode"
    ));
    operation.assert_async().await;
}

#[cfg(feature = "openapi")]
#[tokio::test]
async fn swagger_local_schema_can_be_discovered_but_cannot_change_the_origin() {
    use std::io::Write;
    let mut schema = tempfile::NamedTempFile::new().unwrap();
    writeln!(
        schema,
        "{}",
        serde_json::json!({
            "swagger": "2.0",
            "host": "schema.example.invalid",
            "info": {"title": "Health", "version": "1.0"},
            "paths": {"/health": {"get": {"responses": {"200": {"description": "ok"}}}}}
        })
    )
    .unwrap();
    let origin = "https://api.example.invalid";
    let options = UxcClientOptions::new(ClientProtocol::OpenApi, origin)
        .with_schema_url(schema.path().to_str().unwrap());
    let client = UxcClient::new_with_allowed_origin(options, origin).unwrap();
    assert_eq!(
        client.discover().await.unwrap().title.as_deref(),
        Some("Health")
    );
    assert_origin_rejection(
        client
            .invoke("get:/health", serde_json::json!({}))
            .await
            .unwrap_err(),
    );
}

#[cfg(feature = "jsonrpc")]
#[tokio::test]
async fn openrpc_local_schema_can_be_discovered_but_cannot_change_the_origin() {
    use std::io::Write;
    let mut schema = tempfile::NamedTempFile::new().unwrap();
    writeln!(
        schema,
        "{}",
        serde_json::json!({
            "openrpc": "1.2.6",
            "info": {"title": "Health", "version": "1.0"},
            "servers": [{"url": "https://schema.example.invalid/rpc"}],
            "methods": [{"name": "health", "params": []}]
        })
    )
    .unwrap();
    let origin = "https://api.example.invalid";
    let options = UxcClientOptions::new(ClientProtocol::JsonRpc, origin)
        .with_schema_url(schema.path().to_str().unwrap());
    let client = UxcClient::new_with_allowed_origin(options, origin).unwrap();
    assert_eq!(
        client.discover().await.unwrap().title.as_deref(),
        Some("Health")
    );
    assert_origin_rejection(
        client
            .invoke("health", serde_json::json!({}))
            .await
            .unwrap_err(),
    );
}
