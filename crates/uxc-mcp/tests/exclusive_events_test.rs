use hyper::service::{make_service_fn, service_fn};
use hyper::{Body, Request, Response, Server};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uxc_mcp::{
    CollectEventsParams, EventConsumptionError, EventConsumptionMode, EventGapKind,
    EventRecoveryMode, EventWakeClass, ListEventsParams, McpClient, McpConnectOptions, McpEndpoint,
    McpError, McpHttpAuth, McpRemoteErrorScope, PollEventsParams, ResolveEventParams,
    RoutePredicateMode, RoutePredicateOp,
};

const EVENTS_EXTENSION: &str = "io.modelcontextprotocol/events";
const SECRET_MARKER: &str = "fixture-private-secret-value";
const ALLOWED_ERROR_CODES: &[&str] = &[
    "GET_UPDATES_CONFLICT",
    "AUTHENTICATION_FAILED",
    "PERMISSION_DENIED",
    "INVALID_ARGUMENTS",
    "INVALID_CURSOR",
    "CURSOR_EXPIRED",
    "UNSUPPORTED_CONTRACT_VERSION",
    "IDENTITY_UNAVAILABLE",
    "UPSTREAM_UNAVAILABLE",
    "RATE_LIMITED",
];

struct RecordedRequest {
    method: String,
    params: Value,
    mcp_method: Option<String>,
    mcp_name: Option<String>,
}

struct FakeHttpServer {
    url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeHttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeHttpServer {
    fn start(events_capability: bool) -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let state = requests.clone();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = Server::from_tcp(listener)
            .unwrap()
            .serve(make_service_fn(move |_| {
                let state = state.clone();
                async move {
                    Ok::<_, Infallible>(service_fn(move |request| {
                        let state = state.clone();
                        async move {
                            Ok::<_, Infallible>(
                                handle_http_request(request, state, events_capability).await,
                            )
                        }
                    }))
                }
            }));
        let task = tokio::spawn(async move {
            let _ = server.await;
        });
        Self {
            url,
            requests,
            task,
        }
    }

    fn connect_options(&self) -> McpConnectOptions {
        McpConnectOptions::new(McpEndpoint::StreamableHttp {
            url: self.url.clone(),
            auth: McpHttpAuth::Anonymous,
        })
    }

    fn recorded_methods(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|req| req.method.clone())
            .collect()
    }
}

fn json_response(body: Value) -> Response<Body> {
    Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn handle_http_request(
    request: Request<Body>,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    events_capability: bool,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let body = hyper::body::to_bytes(body).await.unwrap();
    let rpc: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let method = rpc["method"].as_str().unwrap_or("").to_owned();
    let id = rpc["id"].clone();

    if method != "server/discover" {
        requests.lock().unwrap().push(RecordedRequest {
            method: method.clone(),
            params: rpc["params"].clone(),
            mcp_method: parts
                .headers
                .get("mcp-method")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            mcp_name: parts
                .headers
                .get("mcp-name")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
        });
    }

    let mut capabilities = json!({ "tools": {} });
    if events_capability {
        capabilities["extensions"] = json!({ (EVENTS_EXTENSION): {} });
    }

    match method.as_str() {
        "server/discover" => json_response(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "supportedVersions": ["2026-07-28"],
                "capabilities": capabilities,
                "serverInfo": { "name": "fake-exclusive-http", "version": "1.0.0" }
            }
        })),
        "events/list" => json_response(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "events": [
                    {
                        "name": "telegram.bot.updates",
                        "description": "Single-consumer Telegram bot updates stream.",
                        "inputSchema": { "type": "object" },
                        "payloadSchema": { "type": "object" },
                        "delivery": ["poll"],
                        "_meta": {
                            "io.holon.consumption": {
                                "schemaVersion": 1,
                                "mode": "exclusive_single_consumer",
                                "recovery": "offset"
                            }
                        }
                    },
                    {
                        "name": "feishu.mentions",
                        "description": "Live Feishu mentions over shared app connection.",
                        "inputSchema": { "type": "object" },
                        "payloadSchema": { "type": "object" },
                        "delivery": ["poll"],
                        "_meta": {
                            "io.holon.consumption": {
                                "schemaVersion": 1,
                                "mode": "exclusive_single_consumer",
                                "recovery": "live_only"
                            }
                        }
                    },
                    {
                        "name": "github.pr.activity",
                        "description": "Replayable PR activity poll descriptor.",
                        "inputSchema": { "type": "object" },
                        "payloadSchema": { "type": "object" },
                        "delivery": ["poll"]
                    },
                    {
                        "name": "github.repo.events",
                        "description": "Replayable repo events with unrelated extension metadata.",
                        "inputSchema": { "type": "object" },
                        "payloadSchema": { "type": "object" },
                        "delivery": ["poll"],
                        "_meta": {
                            "com.example.telemetry": {
                                "exclusive": true,
                                "mode": "exclusive_single_consumer"
                            }
                        }
                    },
                    {
                        "name": "broken.v2",
                        "delivery": ["poll"],
                        "_meta": {
                            "io.holon.consumption": {
                                "schemaVersion": 2,
                                "mode": "exclusive_single_consumer",
                                "recovery": "live_only"
                            }
                        }
                    },
                    {
                        "name": "broken.extra_field",
                        "delivery": ["poll"],
                        "_meta": {
                            "io.holon.consumption": {
                                "schemaVersion": 1,
                                "mode": "exclusive_single_consumer",
                                "recovery": "offset",
                                "fallbackPerBinding": true
                            }
                        }
                    }
                ]
            }
        })),
        "events/resolve" => {
            let name = rpc["params"]["name"].as_str().unwrap_or("");
            match name {
                "feishu.mentions" => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "schemaVersion": 1,
                        "consumption": {
                            "mode": "exclusive_single_consumer",
                            "recovery": "live_only"
                        },
                        "verifiedUpstream": {
                            "environment": "open.feishu.cn",
                            "principalKind": "feishu_app",
                            "principalId": "cli_example_app_01"
                        },
                        "stream": {
                            "streamId": "live_events",
                            "intakeScopeDigest": "sha256:feishu_live_default",
                            "intakeArguments": {}
                        },
                        "route": {
                            "schemaVersion": 1,
                            "mode": "filtered",
                            "anyOf": [{
                                "allOf": [
                                    { "key": "event_type", "op": "eq", "values": ["im.message.receive_v1"] },
                                    { "key": "mention_open_id", "op": "eq", "values": ["ou_bot_example_01"] }
                                ]
                            }]
                        }
                    }
                })),
                "telegram.bot.updates" => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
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
                            "intakeScopeDigest": "sha256:tg_scope_msg_edit",
                            "intakeArguments": { "allowedUpdates": ["edited_message", "message"] }
                        },
                        "route": {
                            "schemaVersion": 1,
                            "mode": "match_all"
                        }
                    }
                })),
                "invalid.match_all_null_any_of" => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "schemaVersion": 1,
                        "consumption": { "mode": "exclusive_single_consumer", "recovery": "offset" },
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
                        "route": {
                            "schemaVersion": 1,
                            "mode": "match_all",
                            "anyOf": null
                        }
                    }
                })),
                "error.identity_unavailable" => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32000,
                        "message": SECRET_MARKER,
                        "data": {
                            "schemaVersion": 1,
                            "code": "IDENTITY_UNAVAILABLE",
                            "scope": "host",
                            "retryable": true,
                            "retryAfterMs": 1500
                        }
                    }
                })),
                _ => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32602, "message": "unknown descriptor" }
                })),
            }
        }
        "events/collect" => {
            let stream_id = rpc["params"]["streamId"].as_str().unwrap_or("");
            match stream_id {
                "live_events" => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "schemaVersion": 1,
                        "streamId": "live_events",
                        "events": [{
                            "sourceEventId": "feishu:event:ev_201",
                            "eventType": "im.message.receive_v1",
                            "eligibleDescriptors": ["feishu.chat.messages", "feishu.mentions"],
                            "timestamp": "2026-12-16T08:40:00Z",
                            "routingKeys": {
                                "event_type": ["im.message.receive_v1"],
                                "chat_id": ["oc_group_alpha"],
                                "mention_open_id": ["ou_other_user", "ou_bot_example_01"]
                            },
                            "payload": { "chatId": "oc_group_alpha", "messageId": "om_201" },
                            "entityKey": "v1:feishu:open.feishu.cn:oc_group_alpha:message:om_201",
                            "operationKey": "v1:feishu:open.feishu.cn:oc_group_alpha:message:om_201:created:1",
                            "inboxHints": {
                                "subject": "Feishu message in oc_group_alpha",
                                "groupKey": "chat:oc_group_alpha",
                                "summary": "@bot check release",
                                "wakeClass": "windowed",
                                "lifecycle": { "terminal": false }
                            },
                            "descriptorHints": {
                                "feishu.mentions": { "wakeClass": "immediate" }
                            }
                        }],
                        "cursor": "feishu_v1_ep1_seq1",
                        "hasMore": false,
                        "nextPollMs": 2000,
                        "gap": null
                    }
                })),
                "cursor_empty" => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "schemaVersion": 1,
                        "streamId": "cursor_empty",
                        "events": [],
                        "cursor": "",
                        "hasMore": false,
                        "nextPollMs": 2000,
                        "gap": null
                    }
                })),
                "cursor_null" => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "schemaVersion": 1,
                        "streamId": "cursor_null",
                        "events": [],
                        "cursor": null,
                        "hasMore": false,
                        "gap": null
                    }
                })),
                "cursor_missing" => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "schemaVersion": 1,
                        "streamId": "cursor_missing",
                        "events": [],
                        "hasMore": false
                    }
                })),
                "cursor_bad_number" => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "schemaVersion": 1,
                        "streamId": "cursor_bad_number",
                        "events": [],
                        "cursor": 9003,
                        "hasMore": false,
                        "gap": null
                    }
                })),
                "cursor_bad_object" => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "schemaVersion": 1,
                        "streamId": "cursor_bad_object",
                        "events": [],
                        "cursor": { "secret": SECRET_MARKER },
                        "hasMore": false,
                        "gap": null
                    }
                })),
                "gap_disconnect" => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "schemaVersion": 1,
                        "streamId": "gap_disconnect",
                        "events": [],
                        "cursor": "feishu_v1_ep1_seq1_gap1",
                        "hasMore": false,
                        "nextPollMs": 2000,
                        "gap": {
                            "kind": "live_disconnect",
                            "replayable": false,
                            "reason": "long_connection_reconnected",
                            "sinceCursor": "feishu_v1_ep1_seq1",
                            "observedAt": "2026-12-16T08:41:00Z"
                        }
                    }
                })),
                "gap_invalid_replayable" => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "schemaVersion": 1,
                        "streamId": "gap_invalid_replayable",
                        "events": [],
                        "cursor": null,
                        "hasMore": false,
                        "gap": {
                            "kind": "live_disconnect",
                            "replayable": true,
                            "reason": "must_reject_false_replay_claim",
                            "sinceCursor": "feishu_v1_ep1_seq1",
                            "observedAt": "2026-12-16T08:26:00Z"
                        }
                    }
                })),
                "env_forbidden_target" => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "schemaVersion": 1,
                        "streamId": "env_forbidden_target",
                        "events": [{
                            "sourceEventId": "telegram:7700112233:9010",
                            "eventType": "message",
                            "eligibleDescriptors": ["telegram.bot.updates"],
                            "timestamp": "2026-12-16T08:25:00Z",
                            "routingKeys": { "chat_id": ["-1001001"] },
                            "targetAgentId": "agent_admin",
                            "payload": { "updateId": 9010 }
                        }],
                        "cursor": "tg_v1_offset_9010",
                        "hasMore": false,
                        "gap": null
                    }
                })),
                "error_conflict" => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32000,
                        "message": SECRET_MARKER,
                        "data": {
                            "schemaVersion": 1,
                            "code": "GET_UPDATES_CONFLICT",
                            "scope": "host",
                            "retryable": true,
                            "retryAfterMs": 2000
                        }
                    }
                })),
                "error_bool_schema" => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32000,
                        "message": SECRET_MARKER,
                        "data": {
                            "schemaVersion": true,
                            "code": "GET_UPDATES_CONFLICT",
                            "scope": "host",
                            "retryable": true
                        }
                    }
                })),
                "error_bad_retry_after" => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32000,
                        "message": SECRET_MARKER,
                        "data": {
                            "schemaVersion": 1,
                            "code": "GET_UPDATES_CONFLICT",
                            "scope": "host",
                            "retryable": true,
                            "retryAfterMs": "2000"
                        }
                    }
                })),
                _ => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32602, "message": "unknown stream" }
                })),
            }
        }
        "events/poll" => json_response(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "events": [{
                    "eventId": "gh-1",
                    "name": "github.pr.activity",
                    "timestamp": "2026-12-16T08:00:00Z",
                    "data": { "number": 5473 },
                    "entityKey": "v1:github:github.com:holon-run/holon:pr:5473",
                    "operationKey": "v1:github:github.com:holon-run/holon:pr:5473:commented:1",
                    "_meta": { "io.holon.inbox": { "groupKey": "pr:5473" } }
                }],
                "cursor": "gh_cursor_2",
                "hasMore": false
            }
        })),
        "tools/list" => json_response(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": [{ "name": "ping", "description": "Health check" }]
            }
        })),
        "tools/call" => json_response(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{ "type": "text", "text": "pong" }]
            }
        })),
        _ => json_response(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": "method not found" }
        })),
    }
}

#[tokio::test]
async fn http_round_trips_exclusive_contract_vectors_and_preserves_existing_events_and_tools() {
    let server = FakeHttpServer::start(true);
    let mut client = McpClient::connect(server.connect_options()).await.unwrap();

    // 1. events/list preserves _meta and parses declarations without misrecognizing unknown extensions.
    let catalog = client
        .list_events_page(ListEventsParams::default())
        .await
        .unwrap();
    let by_name: BTreeMap<_, _> = catalog
        .events
        .iter()
        .map(|d| (d.name.as_str(), d))
        .collect();

    let tg_decl = by_name["telegram.bot.updates"]
        .consumption_declaration()
        .unwrap()
        .unwrap();
    assert_eq!(tg_decl.schema_version, 1);
    assert_eq!(tg_decl.mode, EventConsumptionMode::ExclusiveSingleConsumer);
    assert_eq!(tg_decl.recovery, Some(EventRecoveryMode::Offset));

    let fs_decl = by_name["feishu.mentions"]
        .consumption_declaration()
        .unwrap()
        .unwrap();
    assert_eq!(fs_decl.mode, EventConsumptionMode::ExclusiveSingleConsumer);
    assert_eq!(fs_decl.recovery, Some(EventRecoveryMode::LiveOnly));

    assert_eq!(
        by_name["github.pr.activity"]
            .consumption_declaration()
            .unwrap(),
        None
    );
    assert!(by_name["github.repo.events"].meta.is_some());
    assert_eq!(
        by_name["github.repo.events"]
            .consumption_declaration()
            .unwrap(),
        None
    );
    assert_eq!(
        by_name["broken.v2"].consumption_declaration().unwrap_err(),
        EventConsumptionError::UnsupportedVersion { version: 2 }
    );
    assert_eq!(
        by_name["broken.extra_field"]
            .consumption_declaration()
            .unwrap_err(),
        EventConsumptionError::InvalidDeclaration
    );

    // 2. events/resolve is single-RPC, side-effect-free, and preserves identity, stream, and route.
    let before_resolve = server.recorded_methods().len();
    let mut resolve_params = ResolveEventParams::new("feishu.mentions");
    resolve_params
        .arguments
        .insert("openId".into(), json!("ou_bot_example_01"));
    resolve_params.installation_scope = Some(Map::new());
    let resolved = client.resolve_event(resolve_params).await.unwrap();
    assert_eq!(
        &server.recorded_methods()[before_resolve..],
        &["events/resolve"]
    );
    {
        let reqs = server.requests.lock().unwrap();
        let req = reqs.last().unwrap();
        assert_eq!(req.mcp_method.as_deref(), Some("events/resolve"));
        assert_eq!(req.mcp_name.as_deref(), Some("feishu.mentions"));
        assert_eq!(req.params["schemaVersion"], 1);
        assert_eq!(req.params["name"], "feishu.mentions");
        assert_eq!(
            req.params["arguments"],
            json!({"openId": "ou_bot_example_01"})
        );
        assert_eq!(req.params["installationScope"], json!({}));
    }
    assert_eq!(resolved.schema_version, 1);
    assert_eq!(
        resolved.consumption.mode,
        EventConsumptionMode::ExclusiveSingleConsumer
    );
    assert_eq!(resolved.consumption.recovery, EventRecoveryMode::LiveOnly);
    assert_eq!(resolved.verified_upstream.environment, "open.feishu.cn");
    assert_eq!(resolved.verified_upstream.principal_kind, "feishu_app");
    assert_eq!(
        resolved.verified_upstream.principal_id,
        "cli_example_app_01"
    );
    assert_eq!(resolved.stream.stream_id, "live_events");
    assert_eq!(
        resolved.stream.intake_scope_digest,
        "sha256:feishu_live_default"
    );
    assert_eq!(resolved.route.mode, RoutePredicateMode::Filtered);
    let branches = resolved.route.any_of.as_ref().unwrap();
    assert_eq!(branches.len(), 1);
    assert_eq!(branches[0].all_of.len(), 2);
    assert_eq!(branches[0].all_of[1].key, "mention_open_id");
    assert_eq!(branches[0].all_of[1].op, RoutePredicateOp::Eq);
    assert_eq!(branches[0].all_of[1].values, vec!["ou_bot_example_01"]);

    // Telegram match_all resolve + intakeArguments
    let tg_resolved = client
        .resolve_event(ResolveEventParams::new("telegram.bot.updates"))
        .await
        .unwrap();
    assert_eq!(tg_resolved.route.mode, RoutePredicateMode::MatchAll);
    assert!(tg_resolved.route.any_of.is_none());
    assert_eq!(
        tg_resolved.stream.intake_arguments.get("allowedUpdates"),
        Some(&json!(["edited_message", "message"]))
    );

    // Invalid match_all with anyOf: null is rejected.
    let err = client
        .resolve_event(ResolveEventParams::new("invalid.match_all_null_any_of"))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        McpError::Protocol {
            json_rpc_code: None,
            message: None
        }
    );

    // Structured error on events/resolve is preserved and redacted.
    let err = client
        .resolve_event(ResolveEventParams::new("error.identity_unavailable"))
        .await
        .unwrap_err();
    assert_eq!(err.json_rpc_code(), Some(-32000));
    let structured = err.structured_remote_error().unwrap();
    assert_eq!(structured.schema_version, 1);
    assert_eq!(
        structured.code(ALLOWED_ERROR_CODES),
        Some("IDENTITY_UNAVAILABLE")
    );
    assert_eq!(structured.scope, McpRemoteErrorScope::Host);
    assert!(structured.retryable);
    assert_eq!(structured.retry_after_ms, Some(1500));
    let rendered = format!("{err} {err:?}");
    assert!(!rendered.contains(SECRET_MARKER));
    assert!(!rendered.contains("IDENTITY_UNAVAILABLE"));

    // 3. events/collect preserves full collected envelope, cursor distinctions, gaps, and errors.
    let mut collect_params = CollectEventsParams::new("live_events");
    collect_params.max_events = Some(100);
    collect_params.max_age_ms = Some(86_400_000);
    let batch = client.collect_events_once(collect_params).await.unwrap();
    {
        let reqs = server.requests.lock().unwrap();
        let req = reqs.last().unwrap();
        assert_eq!(req.mcp_method.as_deref(), Some("events/collect"));
        assert_eq!(req.mcp_name, None);
        assert_eq!(req.params["schemaVersion"], 1);
        assert_eq!(req.params["streamId"], "live_events");
        assert_eq!(req.params["intakeArguments"], json!({}));
        assert_eq!(req.params["cursor"], Value::Null);
        assert_eq!(req.params["maxEvents"], 100);
        assert_eq!(req.params["maxAgeMs"], 86_400_000);
    }
    assert_eq!(batch.cursor.as_deref(), Some("feishu_v1_ep1_seq1"));
    assert_eq!(batch.next_poll_ms, Some(2000));
    assert!(batch.gap.is_none());
    assert_eq!(batch.events.len(), 1);
    let ev = &batch.events[0];
    assert_eq!(ev.source_event_id, "feishu:event:ev_201");
    assert_eq!(ev.event_type, "im.message.receive_v1");
    assert_eq!(
        ev.eligible_descriptors,
        vec!["feishu.chat.messages", "feishu.mentions"]
    );
    assert_eq!(ev.timestamp, "2026-12-16T08:40:00Z");
    assert_eq!(
        ev.routing_keys.get("mention_open_id"),
        Some(&vec![
            "ou_other_user".to_owned(),
            "ou_bot_example_01".to_owned()
        ])
    );
    assert_eq!(
        ev.entity_key.as_deref(),
        Some("v1:feishu:open.feishu.cn:oc_group_alpha:message:om_201")
    );
    assert_eq!(
        ev.operation_key.as_deref(),
        Some("v1:feishu:open.feishu.cn:oc_group_alpha:message:om_201:created:1")
    );
    assert_eq!(
        ev.inbox_hints.as_ref().and_then(|h| h.wake_class),
        Some(EventWakeClass::Windowed)
    );
    assert_eq!(
        ev.descriptor_hints
            .as_ref()
            .and_then(|m| m.get("feishu.mentions"))
            .and_then(|h| h.wake_class),
        Some(EventWakeClass::Immediate)
    );

    // Cursor distinctions: "" vs null vs omitted vs malformed types
    let empty_cursor = client
        .collect_events_once(CollectEventsParams::new("cursor_empty"))
        .await
        .unwrap();
    assert_eq!(empty_cursor.cursor.as_deref(), Some(""));

    let null_cursor = client
        .collect_events_once(CollectEventsParams::new("cursor_null"))
        .await
        .unwrap();
    assert_eq!(null_cursor.cursor, None);

    let missing_cursor = client
        .collect_events_once(CollectEventsParams::new("cursor_missing"))
        .await
        .unwrap();
    assert_eq!(missing_cursor.cursor, None);

    let err = client
        .collect_events_once(CollectEventsParams::new("cursor_bad_number"))
        .await
        .unwrap_err();
    assert_eq!(err, McpError::CollectCursorType { actual: "number" });
    assert_eq!(err.json_rpc_code(), None);

    let err = client
        .collect_events_once(CollectEventsParams::new("cursor_bad_object"))
        .await
        .unwrap_err();
    assert_eq!(err, McpError::CollectCursorType { actual: "object" });
    assert!(!format!("{err} {err:?}").contains(SECRET_MARKER));

    // Gap on empty-events page is preserved and never collapsed to healthy empty page.
    let gap_page = client
        .collect_events_once(CollectEventsParams::new("gap_disconnect"))
        .await
        .unwrap();
    assert!(gap_page.events.is_empty());
    let gap = gap_page.gap.as_ref().expect("gap must not be dropped");
    assert_eq!(gap.kind, EventGapKind::LiveDisconnect);
    assert!(!gap.replayable);
    assert_eq!(gap.reason, "long_connection_reconnected");
    assert_eq!(gap.since_cursor.as_deref(), Some("feishu_v1_ep1_seq1"));
    assert_eq!(gap.observed_at, "2026-12-16T08:41:00Z");

    // Invalid replayable gap and forbidden target field fail closed (never downgraded to empty page).
    let err = client
        .collect_events_once(CollectEventsParams::new("gap_invalid_replayable"))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        McpError::Protocol {
            json_rpc_code: None,
            message: None
        }
    );

    let err = client
        .collect_events_once(CollectEventsParams::new("env_forbidden_target"))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        McpError::Protocol {
            json_rpc_code: None,
            message: None
        }
    );

    // Structured JSON-RPC error vs invalid v1 error.data on events/collect
    let err = client
        .collect_events_once(CollectEventsParams::new("error_conflict"))
        .await
        .unwrap_err();
    assert_eq!(err.json_rpc_code(), Some(-32000));
    let structured = err.structured_remote_error().unwrap();
    assert_eq!(
        structured.code(ALLOWED_ERROR_CODES),
        Some("GET_UPDATES_CONFLICT")
    );
    assert_eq!(structured.scope, McpRemoteErrorScope::Host);
    assert!(structured.retryable);
    assert_eq!(structured.retry_after_ms, Some(2000));
    assert!(!format!("{err} {err:?}").contains(SECRET_MARKER));
    assert!(!format!("{err} {err:?}").contains("GET_UPDATES_CONFLICT"));

    for bad_err_stream in ["error_bool_schema", "error_bad_retry_after"] {
        let err = client
            .collect_events_once(CollectEventsParams::new(bad_err_stream))
            .await
            .unwrap_err();
        assert_eq!(err.json_rpc_code(), Some(-32000));
        assert_eq!(err.structured_remote_error(), None);
        assert!(!format!("{err} {err:?}").contains(SECRET_MARKER));
    }

    // 4. Ordinary events/poll and tools/list + tools/call remain unchanged.
    let poll = client
        .poll_events_once(PollEventsParams::new("github.pr.activity"))
        .await
        .unwrap();
    assert_eq!(poll.cursor.as_deref(), Some("gh_cursor_2"));
    assert_eq!(poll.events.len(), 1);
    assert_eq!(poll.events[0].event_id, "gh-1");
    assert_eq!(
        poll.events[0].entity_key.as_deref(),
        Some("v1:github:github.com:holon-run/holon:pr:5473")
    );

    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "ping");
    let call = client.call_tool("ping", None).await.unwrap();
    assert!(!call.is_error);
    assert_eq!(call.content, vec![json!({"type": "text", "text": "pong"})]);

    client.close().await.unwrap();
}

#[tokio::test]
async fn resolve_and_collect_reject_servers_without_events_capability_without_sending_rpc() {
    let server = FakeHttpServer::start(false);
    let mut client = McpClient::connect(server.connect_options()).await.unwrap();

    assert_eq!(
        client
            .resolve_event(ResolveEventParams::new("telegram.bot.updates"))
            .await
            .unwrap_err(),
        McpError::UnsupportedCapability
    );
    assert_eq!(
        client
            .collect_events_once(CollectEventsParams::new("updates"))
            .await
            .unwrap_err(),
        McpError::UnsupportedCapability
    );
    assert!(server.recorded_methods().is_empty());

    client.close().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_round_trips_exclusive_descriptors_resolve_collect_gap_and_structured_errors() {
    let script = r#"
        IFS= read -r line || exit 1
        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"supportedVersions":["2026-07-28"],"capabilities":{"tools":{},"extensions":{"io.modelcontextprotocol/events":{}}},"serverInfo":{"name":"fake-stdio-exclusive","version":"1"}}}'
        while IFS= read -r line; do
            case "$line" in
                *'"events/list"'*)
                    printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"events":[{"name":"telegram.bot.updates","delivery":["poll"],"_meta":{"io.holon.consumption":{"schemaVersion":1,"mode":"exclusive_single_consumer","recovery":"offset"}}},{"name":"github.repo.events","delivery":["poll"],"_meta":{"io.example.vendor":{"mode":"exclusive_single_consumer","schemaVersion":1}}}]}}'
                    ;;
                *'"events/resolve"'*)
                    printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"schemaVersion":1,"consumption":{"mode":"exclusive_single_consumer","recovery":"offset"},"verifiedUpstream":{"environment":"api.telegram.org","principalKind":"telegram_bot","principalId":"7700112233"},"stream":{"streamId":"updates","intakeScopeDigest":"sha256:tg","intakeArguments":{"allowedUpdates":["message"]}},"route":{"schemaVersion":1,"mode":"filtered","anyOf":[{"allOf":[{"key":"chat_id","op":"eq","values":["-1001001"]}]}]}}}'
                    ;;
                *'"streamId":"updates"'*)
                    printf '%s\n' '{"jsonrpc":"2.0","id":4,"result":{"schemaVersion":1,"streamId":"updates","events":[{"sourceEventId":"telegram:7700112233:9001","eventType":"message","eligibleDescriptors":["telegram.bot.updates"],"timestamp":"2026-12-16T08:30:00Z","routingKeys":{"chat_id":["-1001001"],"update_type":["message"]},"payload":{"updateId":9001}}],"cursor":"","hasMore":false,"nextPollMs":2000,"gap":null}}'
                    ;;
                *'"streamId":"retention_gap"'*)
                    printf '%s\n' '{"jsonrpc":"2.0","id":5,"result":{"schemaVersion":1,"streamId":"retention_gap","events":[],"cursor":null,"hasMore":false,"nextPollMs":2000,"gap":{"kind":"upstream_retention_exceeded","replayable":false,"reason":"checkpoint_older_than_24h_retention","sinceCursor":"tg_v1_offset_9001","observedAt":"2026-12-17T09:00:00Z"}}}'
                    ;;
                *'"streamId":"conflict"'*)
                    printf '%s\n' '{"jsonrpc":"2.0","id":6,"error":{"code":-32000,"message":"fixture-private-secret-value","data":{"schemaVersion":1,"code":"GET_UPDATES_CONFLICT","scope":"host","retryable":true,"retryAfterMs":2000}}}'
                    ;;
                *'"tools/call"'*)
                    printf '%s\n' '{"jsonrpc":"2.0","id":7,"result":{"content":[{"type":"text","text":"stdio-ok"}]}}'
                    ;;
            esac
        done
    "#;
    let mut options = McpConnectOptions::new(McpEndpoint::Stdio {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), script.into(), "fake-stdio-exclusive".into()],
        env_overrides: Default::default(),
    });
    options.timeouts.request = Duration::from_secs(3);
    let mut client = McpClient::connect(options).await.unwrap();

    let list = client
        .list_events_page(ListEventsParams::default())
        .await
        .unwrap();
    assert_eq!(list.events.len(), 2);
    let tg_decl = list.events[0].consumption_declaration().unwrap().unwrap();
    assert_eq!(tg_decl.schema_version, 1);
    assert_eq!(tg_decl.mode, EventConsumptionMode::ExclusiveSingleConsumer);
    assert_eq!(tg_decl.recovery, Some(EventRecoveryMode::Offset));
    assert_eq!(list.events[1].consumption_declaration().unwrap(), None);

    let resolved = client
        .resolve_event(ResolveEventParams::new("telegram.bot.updates"))
        .await
        .unwrap();
    assert_eq!(resolved.verified_upstream.principal_id, "7700112233");
    assert_eq!(resolved.stream.stream_id, "updates");

    let collected = client
        .collect_events_once(CollectEventsParams::new("updates"))
        .await
        .unwrap();
    assert_eq!(collected.cursor.as_deref(), Some(""));
    assert_eq!(
        collected.events[0].source_event_id,
        "telegram:7700112233:9001"
    );
    assert_eq!(
        collected.events[0].routing_keys.get("chat_id"),
        Some(&vec!["-1001001".to_owned()])
    );

    let gap_batch = client
        .collect_events_once(CollectEventsParams::new("retention_gap"))
        .await
        .unwrap();
    assert!(gap_batch.events.is_empty());
    assert_eq!(gap_batch.cursor, None);
    let gap = gap_batch.gap.unwrap();
    assert_eq!(gap.kind, EventGapKind::UpstreamRetentionExceeded);
    assert!(!gap.replayable);

    let conflict_err = client
        .collect_events_once(CollectEventsParams::new("conflict"))
        .await
        .unwrap_err();
    assert_eq!(conflict_err.json_rpc_code(), Some(-32000));
    let structured = conflict_err.structured_remote_error().unwrap();
    assert_eq!(
        structured.code(ALLOWED_ERROR_CODES),
        Some("GET_UPDATES_CONFLICT")
    );
    assert_eq!(structured.scope, McpRemoteErrorScope::Host);
    assert!(structured.retryable);
    assert_eq!(structured.retry_after_ms, Some(2000));
    assert!(!format!("{conflict_err} {conflict_err:?}").contains(SECRET_MARKER));

    let tool = client.call_tool("echo", None).await.unwrap();
    assert_eq!(
        tool.content,
        vec![json!({"type": "text", "text": "stdio-ok"})]
    );

    client.close().await.unwrap();
}
