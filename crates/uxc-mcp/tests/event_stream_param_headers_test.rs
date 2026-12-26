use hyper::service::{make_service_fn, service_fn};
use hyper::{Body, Request, Response, Server};
use serde_json::{json, Map, Value};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use uxc_mcp::{McpClient, McpConnectOptions, McpEndpoint, McpHttpAuth, StreamEventsParams};

const EVENTS_EXTENSION: &str = "io.modelcontextprotocol/events";

/// Headers seen on each events/stream request.
type Seen = Arc<Mutex<Vec<(Option<String>, Option<String>)>>>;

async fn handle(request: Request<Body>, seen: Seen) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let rpc: Value = serde_json::from_slice(&hyper::body::to_bytes(body).await.unwrap()).unwrap();
    let id = rpc["id"].clone();
    let header = |name: &str| {
        parts
            .headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let result = match rpc["method"].as_str().unwrap_or("") {
        "server/discover" => json!({
            "supportedVersions": ["2026-07-28"],
            "capabilities": {"tools": {}, "extensions": {(EVENTS_EXTENSION): {}}},
            "serverInfo": {"name": "fake", "version": "1.0.0"}
        }),
        "events/list" => json!({"events": [{
            "name": "weather.alerts",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "station": {"type": "string", "x-mcp-header": "Station"},
                    "units": {"type": "string"}
                }
            },
            "payloadSchema": {"type": "object"},
            "delivery": ["stream"]
        }]}),
        "events/stream" => {
            seen.lock()
                .unwrap()
                .push((header("mcp-name"), header("mcp-param-station")));
            let frame = |value: Value| format!("event: message\ndata: {value}\n\n");
            let body = [
                frame(json!({
                    "jsonrpc": "2.0", "method": "notifications/events/active",
                    "params": {
                        "cursor": "c1", "heartbeatMs": 50,
                        "_meta": {"io.modelcontextprotocol/subscriptionId": id}
                    }
                })),
                frame(json!({"jsonrpc": "2.0", "id": id, "result": {}})),
            ]
            .concat();
            return Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from(body))
                .unwrap();
        }
        other => panic!("unexpected method {other}"),
    };
    Response::builder()
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string(),
        ))
        .unwrap()
}

/// SEP-3415: a client MUST mirror `x-mcp-header` arguments into
/// `Mcp-Param-{Name}` on `events/stream`, as on `events/poll`.
#[tokio::test]
async fn events_stream_sends_mcp_param_headers_for_annotated_arguments() {
    let seen: Seen = Arc::default();
    let state = seen.clone();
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
                    async move { Ok::<_, Infallible>(handle(request, state).await) }
                }))
            }
        }));
    let task = tokio::spawn(async move {
        let _ = server.await;
    });

    let mut client = McpClient::connect(McpConnectOptions::new(McpEndpoint::StreamableHttp {
        url,
        auth: McpHttpAuth::Anonymous,
    }))
    .await
    .unwrap();
    let mut arguments = Map::new();
    arguments.insert("station".into(), json!("KSEA"));
    arguments.insert("units".into(), json!("metric"));
    let mut params = StreamEventsParams::new("weather.alerts");
    params.arguments = arguments;
    let _stream = client.open_event_stream(params).await.unwrap();

    let seen = seen.lock().unwrap().clone();
    task.abort();
    assert_eq!(
        seen,
        vec![(Some("weather.alerts".to_owned()), Some("KSEA".to_owned()))]
    );
}
