use mockito::{Matcher, Server};
use serde_json::json;
use uxc_mcp::{McpClient, McpConnectOptions, McpEndpoint, McpHttpAuth};

const KNOWN: &[&str] = &["GET_UPDATES_CONFLICT", "AUTHENTICATION_FAILED"];

#[cfg(unix)]
#[tokio::test]
async fn stdio_classifies_only_the_rpc_envelope_and_a_bounded_category() {
    let script = r#"
        IFS= read -r line || exit 1
        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}}'
        id=1
        for data in "$@"; do
            IFS= read -r line || exit 1
            id=$((id + 1))
            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32000,"message":"fixture-private-envelope","data":%s}}\n' "$id" "$data"
        done
        while IFS= read -r line; do :; done
    "#;
    let categories = [
        (json!("GET_UPDATES_CONFLICT"), Some("GET_UPDATES_CONFLICT")),
        (
            json!("AUTHENTICATION_FAILED"),
            Some("AUTHENTICATION_FAILED"),
        ),
        (json!(null), None),
        (json!(409), None),
        (json!(""), None),
        (json!("UNKNOWN_CATEGORY"), None),
        (json!("PRIVATE\nTEXT"), None),
        (json!("URL_HTTPS://EXAMPLE.INVALID"), None),
        (json!("É"), None),
        (json!("A".repeat(65)), None),
    ];
    let args = ["-c", script, "stdio-fixture"]
        .map(str::to_owned)
        .into_iter()
        .chain(categories.iter().map(|(code, _)| {
            json!({
                "code": code,
                "jsonrpc_code": -32601,
                "jsonrpc_message": "fixture-private-details",
                "message": "fixture-private-message",
                "http_status": 409
            })
            .to_string()
        }))
        .collect();
    let mut options = McpConnectOptions::new(McpEndpoint::Stdio {
        program: "/bin/sh".into(),
        args,
        env_overrides: Default::default(),
    });
    options.timeouts.request = std::time::Duration::from_secs(2);
    let mut client = McpClient::connect(options).await.unwrap();
    for (declared, expected) in categories {
        let err = client.list_tools().await.unwrap_err();
        assert_eq!(err.json_rpc_code(), Some(-32000));
        assert_eq!(err.remote_category(KNOWN), expected);
        if let Some(invalid) = declared
            .as_str()
            .filter(|code| expected.is_none() && *code != "UNKNOWN_CATEGORY")
        {
            assert_eq!(err.remote_category(&[invalid]), None);
        }
        assert_eq!(err.http_status(), None);
        let rendered = format!("{err} {err:?}");
        assert!(!rendered.contains("fixture-private"));
        if let Some(category) = expected {
            assert!(!rendered.contains(category));
        }
    }
    let err = client.list_tools().await.unwrap_err();
    assert_eq!(err, uxc_mcp::McpError::Timeout);
    assert_eq!(err.json_rpc_code(), None);
    assert_eq!(err.remote_category(KNOWN), None);
    assert_eq!(err.http_status(), None);
    client.close().await.unwrap();
}

#[tokio::test]
async fn http_distinguishes_observed_status_from_rpc_data_and_local_errors() {
    let mut server = Server::new_async().await;
    let _handshake = server
        .mock("POST", "/")
        .match_header("mcp-method", "server/discover")
        .with_header("content-type", "application/json")
        .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}}"#)
        .create_async()
        .await;
    let mut client = McpClient::connect(McpConnectOptions::new(McpEndpoint::StreamableHttp {
        url: server.url(),
        auth: McpHttpAuth::Anonymous,
    }))
    .await
    .unwrap();
    for (id, status, body, expected) in [
        (
            2,
            200,
            json!({
                "jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"fixture-private",
                "data":{"code":"GET_UPDATES_CONFLICT","jsonrpc_code":-1,"http_status":409}}
            }),
            (Some(-32000), Some("GET_UPDATES_CONFLICT"), Some(200)),
        ),
        (
            3,
            409,
            json!({"jsonrpc":"2.0","id":123,"error":{"code":-32000,"message":"fixture-private"}}),
            (None, None, Some(409)),
        ),
        (4, 409, json!(null), (None, None, Some(409))),
        (5, 403, json!(null), (None, None, Some(403))),
        (
            6,
            200,
            json!({"jsonrpc_code":-32000,"code":"AUTHENTICATION_FAILED"}),
            (None, None, None),
        ),
    ] {
        let mock = server
            .mock("POST", "/")
            .match_header("mcp-method", "tools/list")
            .match_body(Matcher::PartialJson(json!({"id": id})))
            .with_status(status)
            .with_header("content-type", "application/json")
            .with_body(body.to_string())
            .create_async()
            .await;
        let err = client.list_tools().await.unwrap_err();
        assert_eq!(
            (
                err.json_rpc_code(),
                err.remote_category(KNOWN),
                err.http_status()
            ),
            expected
        );
        assert_eq!(err.is_authentication(), status == 403);
        assert!(!format!("{err} {err:?}").contains("fixture-private"));
        mock.assert_async().await;
    }
    client.close().await.unwrap();
}
