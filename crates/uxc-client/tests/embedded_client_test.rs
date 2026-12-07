//! Standalone integration tests for `uxc-client` verifying zero `~/.uxc/`
//! coupling, OpenAPI / GraphQL / JSON-RPC discovery and invocation,
//! `CredentialProvider` 401 refresh retry, and secret redaction.

use async_trait::async_trait;
use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use uxc_client::{
    ClientAuth, ClientError, ClientProtocol, CredentialError, CredentialProvider,
    ManagedCredentials, UxcClient, UxcClientOptions,
};

struct RotatingProvider {
    tokens: Vec<String>,
    calls: AtomicUsize,
    refreshed: Arc<Mutex<Vec<String>>>,
}

impl RotatingProvider {
    fn new(tokens: Vec<&str>) -> (Self, Arc<Mutex<Vec<String>>>) {
        let refreshed = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                tokens: tokens.into_iter().map(ToOwned::to_owned).collect(),
                calls: AtomicUsize::new(0),
                refreshed: refreshed.clone(),
            },
            refreshed,
        )
    }
}

#[async_trait]
impl CredentialProvider for RotatingProvider {
    async fn credentials(&self) -> Result<ManagedCredentials, CredentialError> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        let token = self
            .tokens
            .get(idx)
            .or_else(|| self.tokens.last())
            .cloned()
            .unwrap_or_default();
        Ok(ManagedCredentials::bearer(token))
    }

    async fn on_refresh(&self, credentials: &ManagedCredentials) -> Result<(), CredentialError> {
        if let Some(token) = &credentials.token {
            self.refreshed.lock().unwrap().push(token.clone());
        }
        Ok(())
    }
}

#[cfg(feature = "openapi")]
#[tokio::test]
async fn openapi_discover_list_describe_and_invoke_with_memory_cache_and_managed_auth() {
    let mut server = mockito::Server::new_async().await;
    let schema_url = format!("{}/openapi.json", server.url());

    // Expect schema to be fetched only once thanks to UxcClient's in-memory cache
    // (discover_schema_url checks once, fetch_schema loads once = 2 hits on first fetch,
    // then 0 hits across list_operations, describe_operation, and invoke).
    let schema_mock = server
        .mock("GET", "/openapi.json")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{
              "openapi": "3.0.3",
              "info": {
                "title": "Workspace API",
                "version": "2.1.0",
                "description": "Manage workspace items"
              },
              "paths": {
                "/projects/{project_id}/items": {
                  "post": {
                    "summary": "Create item",
                    "parameters": [
                      {"name": "project_id", "in": "path", "required": true, "schema": {"type": "string"}},
                      {"name": "dry_run", "in": "query", "required": false, "schema": {"type": "boolean"}}
                    ],
                    "requestBody": {
                      "required": true,
                      "content": {
                        "application/json": {
                          "schema": {
                            "type": "object",
                            "required": ["title"],
                            "properties": {
                              "title": {"type": "string"}
                            }
                          }
                        }
                      }
                    },
                    "responses": {
                      "201": {"description": "Created"}
                    }
                  }
                },
                "/health": {
                  "get": {
                    "summary": "Health check",
                    "responses": {"200": {"description": "OK"}}
                  }
                }
              }
            }"#,
        )
        .expect(2)
        .create_async()
        .await;

    let invoke_mock = server
        .mock("POST", "/projects/proj-42/items?dry_run=true")
        .match_header("authorization", "Bearer secret-openapi-token")
        .match_header("x-tenant", "acme")
        .match_body(mockito::Matcher::Json(
            json!({ "title": "Ship uxc-client" }),
        ))
        .with_status(201)
        .with_header("content-type", "application/json")
        .with_body(r#"{"id":"item-1","title":"Ship uxc-client"}"#)
        .expect(1)
        .create_async()
        .await;

    let mut creds = ManagedCredentials::bearer("secret-openapi-token");
    creds
        .headers
        .push(("x-tenant".to_string(), "acme".to_string()));

    let client = UxcClient::new(
        UxcClientOptions::new(ClientProtocol::OpenApi, server.url())
            .with_schema_url(schema_url)
            .with_auth(ClientAuth::Managed(creds))
            .with_timeout(Duration::from_secs(5)),
    )
    .expect("client constructs");

    let info = client.discover().await.expect("discover succeeds");
    assert_eq!(info.protocol, ClientProtocol::OpenApi);
    assert_eq!(info.title.as_deref(), Some("Workspace API"));
    assert_eq!(info.version.as_deref(), Some("2.1.0"));
    assert_eq!(info.description.as_deref(), Some("Manage workspace items"));

    let ops = client
        .list_operations()
        .await
        .expect("list_operations succeeds");
    let op_ids: Vec<&str> = ops.iter().map(|o| o.operation_id.as_str()).collect();
    assert_eq!(
        op_ids,
        vec!["get:/health", "post:/projects/{project_id}/items"]
    );
    assert!(ops[1].input_schema.is_some());

    let detail = client
        .describe_operation("post:/projects/{project_id}/items")
        .await
        .expect("describe_operation succeeds");
    assert!(detail.input_schema.is_some());

    let outcome = client
        .invoke(
            "post:/projects/{project_id}/items",
            json!({
                "project_id": "proj-42",
                "dry_run": true,
                "title": "Ship uxc-client"
            }),
        )
        .await
        .expect("invoke succeeds");
    assert_eq!(outcome.status_code, Some(201));
    assert_eq!(outcome.data["id"], "item-1");

    schema_mock.assert_async().await;
    invoke_mock.assert_async().await;
}

#[cfg(feature = "openapi")]
#[tokio::test]
async fn openapi_path_parameters_stay_in_their_template_segment() {
    let mut server = mockito::Server::new_async().await;
    let _schema = server
        .mock("GET", "/openapi.json")
        .with_header("content-type", "application/json")
        .with_body(
            r#"{
              "openapi": "3.0.3",
              "info": {"title": "Files API", "version": "1.0.0"},
              "paths": {
                "/files/{file_id}/metadata": {
                  "post": {
                    "parameters": [
                      {"name": "file_id", "in": "path", "required": true, "schema": {"type": "string"}}
                    ],
                    "responses": {"200": {"description": "ok"}}
                  }
                }
              }
            }"#,
        )
        .create_async()
        .await;

    let valid_paths = [
        ("reports/annual", "/files/reports%2Fannual/metadata"),
        ("v1.2.3", "/files/v1.2.3/metadata"),
        ("alice.smith", "/files/alice.smith/metadata"),
        ("file.json", "/files/file.json/metadata"),
    ];
    // Catch every business request, so the count also rules out requests for invalid values.
    let invoke = server
        .mock("POST", mockito::Matcher::Any)
        .with_header("content-type", "application/json")
        .with_body_from_request(|request| {
            json!({"path": request.path_and_query()})
                .to_string()
                .into_bytes()
        })
        .expect(valid_paths.len())
        .create_async()
        .await;

    let client = UxcClient::new(
        UxcClientOptions::new(ClientProtocol::OpenApi, server.url())
            .with_schema_url(format!("{}/openapi.json", server.url())),
    )
    .expect("client constructs");
    let operation = "post:/files/{file_id}/metadata";

    for file_id in ["", ".", ".."] {
        let err = client
            .invoke(operation, json!({"file_id": file_id}))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ClientError::InvalidArguments(ref message) if message.contains("file_id")
        ));
    }

    for (file_id, path) in valid_paths {
        let outcome = client
            .invoke(operation, json!({"file_id": file_id}))
            .await
            .expect("invoke succeeds");
        assert_eq!(outcome.data["path"], path);
    }
    invoke.assert_async().await;
}

#[cfg(feature = "graphql")]
#[tokio::test]
async fn graphql_discover_list_and_invoke_query() {
    let mut server = mockito::Server::new_async().await;

    let introspection_mock = server
        .mock("POST", "/")
        .match_header("authorization", "Bearer gql-secret")
        .match_body(mockito::Matcher::Regex("__schema".to_string()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{
              "data": {
                "__schema": {
                  "queryType": {
                    "name": "Query",
                    "description": "Root query",
                    "fields": [
                      {
                        "name": "user",
                        "description": "Look up a user",
                        "args": [
                          {
                            "name": "id",
                            "description": "User ID",
                            "type": {"kind": "NON_NULL", "name": null, "ofType": {"kind": "SCALAR", "name": "ID", "ofType": null}},
                            "defaultValue": null
                          }
                        ],
                        "type": {"kind": "OBJECT", "name": "User", "ofType": null}
                      }
                    ]
                  },
                  "mutationType": {
                    "name": "Mutation",
                    "description": "Root mutation",
                    "fields": [
                      {
                        "name": "renameUser",
                        "description": "Rename a user",
                        "args": [
                          {
                            "name": "id",
                            "description": "User ID",
                            "type": {"kind": "NON_NULL", "name": null, "ofType": {"kind": "SCALAR", "name": "ID", "ofType": null}},
                            "defaultValue": null
                          },
                          {
                            "name": "name",
                            "description": "New name",
                            "type": {"kind": "NON_NULL", "name": null, "ofType": {"kind": "SCALAR", "name": "String", "ofType": null}},
                            "defaultValue": null
                          }
                        ],
                        "type": {"kind": "OBJECT", "name": "User", "ofType": null}
                      }
                    ]
                  },
                  "subscriptionType": null,
                  "types": [
                    {
                      "kind": "OBJECT",
                      "name": "Query",
                      "fields": [
                        {
                          "name": "user",
                          "description": "Look up a user",
                          "args": [
                            {
                              "name": "id",
                              "description": "User ID",
                              "type": {"kind": "NON_NULL", "name": null, "ofType": {"kind": "SCALAR", "name": "ID", "ofType": null}},
                              "defaultValue": null
                            }
                          ],
                          "type": {"kind": "OBJECT", "name": "User", "ofType": null}
                        }
                      ]
                    },
                    {
                      "kind": "OBJECT",
                      "name": "Mutation",
                      "fields": [
                        {
                          "name": "renameUser",
                          "description": "Rename a user",
                          "args": [
                            {
                              "name": "id",
                              "description": "User ID",
                              "type": {"kind": "NON_NULL", "name": null, "ofType": {"kind": "SCALAR", "name": "ID", "ofType": null}},
                              "defaultValue": null
                            },
                            {
                              "name": "name",
                              "description": "New name",
                              "type": {"kind": "NON_NULL", "name": null, "ofType": {"kind": "SCALAR", "name": "String", "ofType": null}},
                              "defaultValue": null
                            }
                          ],
                          "type": {"kind": "OBJECT", "name": "User", "ofType": null}
                        }
                      ]
                    },
                    {
                      "kind": "OBJECT",
                      "name": "User",
                      "fields": [
                        {"name": "id", "args": [], "type": {"kind": "SCALAR", "name": "ID", "ofType": null}},
                        {"name": "name", "args": [], "type": {"kind": "SCALAR", "name": "String", "ofType": null}}
                      ]
                    },
                    {"kind": "SCALAR", "name": "ID"},
                    {"kind": "SCALAR", "name": "String"}
                  ]
                }
              }
            }"#,
        )
        .expect(1)
        .create_async()
        .await;

    let query_mock = server
        .mock("POST", "/")
        .match_header("authorization", "Bearer gql-secret")
        .match_body(mockito::Matcher::Regex("user\\(".to_string()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"data":{"user":{"id":"u1","name":"Ada"}}}"#)
        .expect(1)
        .create_async()
        .await;

    let mutation_error_mock = server
        .mock("POST", "/")
        .match_header("authorization", "Bearer gql-secret")
        .match_body(mockito::Matcher::Regex("renameUser\\(".to_string()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"data":null,"errors":[{"message":"permission denied for gql-secret"}]}"#)
        .expect(1)
        .create_async()
        .await;

    let client = UxcClient::new(
        UxcClientOptions::new(ClientProtocol::GraphQl, server.url()).with_auth(
            ClientAuth::Managed(ManagedCredentials::bearer("gql-secret")),
        ),
    )
    .unwrap();

    let info = client.discover().await.unwrap();
    assert_eq!(info.protocol, ClientProtocol::GraphQl);
    assert_eq!(info.title.as_deref(), Some("GraphQL"));

    let ops = client.list_operations().await.unwrap();
    let op_ids: Vec<&str> = ops.iter().map(|o| o.operation_id.as_str()).collect();
    assert_eq!(op_ids, vec!["mutation/renameUser", "query/user"]);
    assert!(ops.iter().all(|o| o.input_schema.is_some()));

    let outcome = client
        .invoke("query/user", json!({ "id": "u1" }))
        .await
        .unwrap();
    assert_eq!(outcome.data["user"]["name"], "Ada");

    let gql_err = client
        .invoke(
            "mutation/renameUser",
            json!({ "id": "u1", "name": "Grace" }),
        )
        .await
        .unwrap_err();
    match &gql_err {
        ClientError::Upstream { message, .. } => {
            assert!(message.contains("permission denied"));
            assert!(!message.contains("gql-secret"));
            assert!(message.contains("[redacted]"));
        }
        other => panic!("expected Upstream GraphQL error, got {other:?}"),
    }

    introspection_mock.assert_async().await;
    query_mock.assert_async().await;
    mutation_error_mock.assert_async().await;
}

#[cfg(feature = "jsonrpc")]
#[tokio::test]
async fn jsonrpc_discover_list_and_invoke_with_basic_auth() {
    let mut server = mockito::Server::new_async().await;

    let discover_mock = server
        .mock("POST", "/")
        .match_header("authorization", "Basic ZGV2OnNlY3JldC1wYXNz")
        .match_body(mockito::Matcher::Regex("rpc\\.discover".to_string()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{
              "jsonrpc": "2.0",
              "id": 1,
              "result": {
                "openrpc": "1.3.2",
                "info": {"title": "Math RPC", "version": "1.0.0"},
                "methods": [
                  {
                    "name": "math.add",
                    "summary": "Add two integers",
                    "params": [
                      {"name": "a", "required": true, "schema": {"type": "integer"}},
                      {"name": "b", "required": true, "schema": {"type": "integer"}}
                    ],
                    "result": {"name": "sum", "schema": {"type": "integer"}}
                  }
                ]
              }
            }"#,
        )
        .expect(1)
        .create_async()
        .await;

    let invoke_mock = server
        .mock("POST", "/")
        .match_header("authorization", "Basic ZGV2OnNlY3JldC1wYXNz")
        .match_body(mockito::Matcher::Regex(
            "\"method\":\"math\\.add\"".to_string(),
        ))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"jsonrpc":"2.0","id":2,"result":7}"#)
        .expect(1)
        .create_async()
        .await;

    let client = UxcClient::new(
        UxcClientOptions::new(ClientProtocol::JsonRpc, server.url()).with_auth(
            ClientAuth::Managed(ManagedCredentials::basic("dev", "secret-pass")),
        ),
    )
    .unwrap();

    let info = client.discover().await.unwrap();
    assert_eq!(info.title.as_deref(), Some("Math RPC"));

    let ops = client.list_operations().await.unwrap();
    assert_eq!(ops.len(), 1);
    assert_eq!(ops[0].operation_id, "math.add");
    assert!(ops[0].input_schema.is_some());

    let outcome = client
        .invoke("math.add", json!({ "a": 3, "b": 4 }))
        .await
        .unwrap();
    assert_eq!(outcome.data, json!(7));

    discover_mock.assert_async().await;
    invoke_mock.assert_async().await;
}

#[cfg(feature = "openapi")]
#[tokio::test]
async fn credential_provider_refreshes_on_401_and_errors_redact_secrets() {
    let mut server = mockito::Server::new_async().await;
    let schema_url = format!("{}/openapi.json", server.url());

    let _schema = server
        .mock("GET", "/openapi.json")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{
              "openapi": "3.0.0",
              "info": {"title": "Auth API", "version": "1.0.0"},
              "paths": {
                "/ping": {
                  "get": {"responses": {"200": {"description": "ok"}}}
                },
                "/explode": {
                  "get": {"responses": {"200": {"description": "ok"}}}
                },
                "/throttled": {
                  "get": {"responses": {"200": {"description": "ok"}}}
                }
              }
            }"#,
        )
        .create_async()
        .await;

    let _unauth = server
        .mock("GET", "/ping")
        .match_header("authorization", "Bearer expired-secret-1")
        .with_status(401)
        .expect(1)
        .create_async()
        .await;

    let _ok = server
        .mock("GET", "/ping")
        .match_header("authorization", "Bearer fresh-secret-2")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"pong":true}"#)
        .expect(1)
        .create_async()
        .await;

    let _explode = server
        .mock("GET", "/explode")
        .match_header("authorization", "Bearer fresh-secret-2")
        .with_status(500)
        .with_body("upstream leaked fresh-secret-2 in body")
        .expect(1)
        .create_async()
        .await;

    let _throttled = server
        .mock("GET", "/throttled")
        .match_header("authorization", "Bearer fresh-secret-2")
        .with_status(429)
        .with_body("slow down")
        .expect(1)
        .create_async()
        .await;

    let (provider, refreshed_log) = RotatingProvider::new(vec![
        "expired-secret-1", // schema check
        "expired-secret-1", // schema fetch
        "expired-secret-1", // /ping first attempt -> 401
        "fresh-secret-2",   // /ping retry -> 200
        "fresh-secret-2",   // /explode -> 500
        "fresh-secret-2",   // /throttled -> 429
    ]);

    let client = UxcClient::new_with_allowed_origin(
        UxcClientOptions::new(ClientProtocol::OpenApi, server.url())
            .with_schema_url(schema_url)
            .with_auth(ClientAuth::Managed(
                ManagedCredentials::default().with_provider(provider),
            )),
        &server.url(),
    )
    .unwrap();

    // 401 refresh retry succeeds and notifies on_refresh.
    let ping = client.invoke("get:/ping", json!({})).await.unwrap();
    assert_eq!(ping.data["pong"], true);
    assert_eq!(
        refreshed_log.lock().unwrap().as_slice(),
        &["fresh-secret-2"]
    );

    // 500 error body containing a secret is redacted before surfacing to caller.
    let err = client.invoke("get:/explode", json!({})).await.unwrap_err();
    match &err {
        ClientError::Upstream { status, message } => {
            assert_eq!(*status, Some(500));
            assert!(!message.contains("fresh-secret-2"));
            assert!(message.contains("[redacted]"));
        }
        other => panic!("expected Upstream 500 error, got {other:?}"),
    }

    // 429 maps to RateLimited.
    let limited = client
        .invoke("get:/throttled", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(limited, ClientError::RateLimited));

    // Invalid operation & non-object arguments & invalid config URL.
    let missing = client.invoke("get:/nope", json!({})).await.unwrap_err();
    assert!(matches!(missing, ClientError::OperationNotFound(_)));

    let bad_args = client
        .invoke("get:/ping", json!("not-an-object"))
        .await
        .unwrap_err();
    assert!(matches!(bad_args, ClientError::InvalidArguments(_)));

    let bad_cfg = UxcClient::new(UxcClientOptions::new(
        ClientProtocol::OpenApi,
        "https://user:pass@example.com",
    ));
    assert!(matches!(bad_cfg, Err(ClientError::Configuration(_))));
}
