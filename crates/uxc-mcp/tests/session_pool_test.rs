use hyper::service::{make_service_fn, service_fn};
use hyper::{Body, Method, Request, Response, Server, StatusCode};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use uxc_mcp::{
    ListEventsParams, McpConnectOptions, McpEndpoint, McpError, McpHttpAuth, McpSessionPolicy,
    McpSessionPool, McpTimeouts,
};

const STATEFUL_STDIO_MCP_PY: &str = r#"
import json, os, sys

spawn_log = os.environ.get("SPAWN_LOG_PATH")
if spawn_log:
    with open(spawn_log, "a") as f:
        f.write(f"{os.getpid()}\n")

counter = 0
list_tools_hits = 0
list_events_hits = 0
tool_version = 1
capabilities = {"tools": {"listChanged": True}}
if not os.environ.get("TEST_NO_EVENTS"):
    capabilities["extensions"] = {"io.modelcontextprotocol/events": {}}

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    method = req.get("method")
    req_id = req.get("id")
    if method == "server/discover":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "resultType": "complete",
                "supportedVersions": ["2026-07-28"],
                "capabilities": capabilities,
                "serverInfo": {"name": "stateful-py-mcp", "version": "1.0.0"},
            },
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2025-11-25",
                "capabilities": capabilities,
                "serverInfo": {"name": "stateful-py-mcp", "version": "1.0.0"},
            },
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        list_tools_hits += 1
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [
                    {
                        "name": f"bump_v{tool_version}",
                        "description": f"hits={list_tools_hits}",
                        "inputSchema": {"type": "object"},
                    }
                ]
            },
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "events/list":
        list_events_hits += 1
        cursor = req.get("params", {}).get("cursor")
        resp = {"jsonrpc": "2.0", "id": req_id}
        if cursor is None:
            resp["result"] = {
                "events": [{"name": "first", "description": f"hits={list_events_hits}"}],
                "nextCursor": "page+/=",
            }
        elif cursor == "page+/=":
            if os.environ.get("TEST_EVENTS_DISCONNECT"):
                sys.exit(0)
            resp["result"] = {"events": [{"name": "second"}]}
        else:
            resp["error"] = {"code": -32602, "message": "unexpected cursor"}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        name = req.get("params", {}).get("name", "")
        if name == "bump":
            counter += 1
            resp = {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "isError": False,
                    "content": [{"type": "text", "text": f"count={counter}"}],
                    "structuredContent": {"pid": os.getpid(), "count": counter},
                },
            }
            sys.stdout.write(json.dumps(resp) + "\n")
            sys.stdout.flush()
        elif name == "emit_list_changed":
            tool_version += 1
            notif = {"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}
            sys.stdout.write(json.dumps(notif) + "\n")
            resp = {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "isError": False,
                    "content": [{"type": "text", "text": "changed"}],
                    "structuredContent": {"version": tool_version},
                },
            }
            sys.stdout.write(json.dumps(resp) + "\n")
            sys.stdout.flush()
        else:
            resp = {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "isError": True,
                    "content": [{"type": "text", "text": f"unknown tool {name}"}],
                },
            }
            sys.stdout.write(json.dumps(resp) + "\n")
            sys.stdout.flush()
"#;

fn stdio_options(spawn_log: Option<&Path>) -> McpConnectOptions {
    let mut env_overrides = HashMap::new();
    if let Some(path) = spawn_log {
        env_overrides.insert("SPAWN_LOG_PATH".into(), path.display().to_string());
    }
    McpConnectOptions {
        endpoint: McpEndpoint::Stdio {
            program: "python3".into(),
            args: vec!["-u".into(), "-c".into(), STATEFUL_STDIO_MCP_PY.into()],
            env_overrides,
        },
        timeouts: McpTimeouts {
            connect: Duration::from_secs(5),
            request: Duration::from_secs(5),
            close: Duration::from_secs(2),
        },
    }
}

#[tokio::test]
async fn stdio_session_pool_reuses_stateful_process_and_enforces_single_flight() {
    let dir = tempfile::tempdir().expect("tempdir");
    let spawn_log = dir.path().join("spawns.log");
    let pool = McpSessionPool::new();
    let policy = McpSessionPolicy::with_idle_ttl_secs(60);

    // 4 concurrent cold callers on the same key must spawn exactly one child PID.
    let mut handles = Vec::new();
    for _ in 0..4 {
        let p = pool.clone();
        let opts = stdio_options(Some(&spawn_log));
        let pol = policy.clone();
        handles.push(tokio::spawn(async move {
            p.call_tool("agent-a:browser", opts, pol, "bump", None)
                .await
                .expect("call_tool")
        }));
    }

    let mut counts = Vec::new();
    let mut pids = Vec::new();
    for h in handles {
        let res = h.await.expect("join");
        assert!(!res.is_error);
        let sc = res.structured_content.expect("structured_content");
        pids.push(sc["pid"].as_u64().expect("pid"));
        counts.push(sc["count"].as_u64().expect("count"));
    }
    counts.sort();
    assert_eq!(counts, vec![1, 2, 3, 4]);
    assert!(pids.iter().all(|&pid| pid == pids[0]));

    let logged = std::fs::read_to_string(&spawn_log).expect("read spawn log");
    let spawned_lines: Vec<&str> = logged.lines().collect();
    assert_eq!(
        spawned_lines.len(),
        1,
        "expected single-flight spawn: {logged}"
    );

    let snapshots = pool.list_sessions().await;
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].session_key, "agent-a:browser");
    assert_eq!(snapshots[0].transport, "stdio");
    assert_eq!(snapshots[0].child_pid, Some(pids[0] as u32));
    assert_eq!(snapshots[0].reuse_count, 4);

    pool.shutdown().await;
}

#[tokio::test]
async fn stdio_pool_caches_tools_and_invalidates_on_list_changed_notification() {
    let pool = McpSessionPool::new();
    let policy = McpSessionPolicy::with_idle_ttl_secs(60);

    let first = pool
        .list_tools("k-cache", stdio_options(None), policy.clone())
        .await
        .expect("first list_tools");
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].name, "bump_v1");
    assert_eq!(first[0].description.as_deref(), Some("hits=1"));

    // Second call serves from cache (server list_tools_hits remains 1).
    let second = pool
        .list_tools("k-cache", stdio_options(None), policy.clone())
        .await
        .expect("cached list_tools");
    assert_eq!(second[0].description.as_deref(), Some("hits=1"));

    // Server emits notifications/tools/list_changed and bumps version to v2.
    let changed = pool
        .call_tool(
            "k-cache",
            stdio_options(None),
            policy.clone(),
            "emit_list_changed",
            None,
        )
        .await
        .expect("emit_list_changed");
    assert!(!changed.is_error);

    let third = pool
        .list_tools("k-cache", stdio_options(None), policy)
        .await
        .expect("refreshed list_tools");
    assert_eq!(third[0].name, "bump_v2");
    assert_eq!(third[0].description.as_deref(), Some("hits=2"));

    pool.shutdown().await;
}

#[tokio::test]
async fn exclusive_keys_evict_prior_owner_before_connecting_replacement() {
    let pool = McpSessionPool::new();
    let policy = McpSessionPolicy {
        idle_ttl: Some(Duration::from_secs(60)),
        exclusive_keys: vec!["chrome-profile:default".into()],
        cache_tools: true,
    };

    let res_a = pool
        .call_tool("sess-a", stdio_options(None), policy.clone(), "bump", None)
        .await
        .expect("sess-a");
    let pid_a = res_a.structured_content.unwrap()["pid"].as_u64().unwrap();
    assert_eq!(pool.list_sessions().await.len(), 1);

    let res_b = pool
        .call_tool("sess-b", stdio_options(None), policy, "bump", None)
        .await
        .expect("sess-b");
    let pid_b = res_b.structured_content.unwrap()["pid"].as_u64().unwrap();
    assert_ne!(pid_a, pid_b);

    let sessions = pool.list_sessions().await;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_key, "sess-b");
    assert_eq!(sessions[0].exclusive_keys, vec!["chrome-profile:default"]);

    pool.shutdown().await;
}

#[tokio::test]
async fn idle_reaper_and_evict_matching_and_shutdown_clean_up_sessions() {
    let pool = McpSessionPool::new();
    let short_policy = McpSessionPolicy {
        idle_ttl: Some(Duration::from_millis(80)),
        exclusive_keys: vec![],
        cache_tools: false,
    };

    let _ = pool
        .call_tool(
            "agent-1:s1",
            stdio_options(None),
            short_policy.clone(),
            "bump",
            None,
        )
        .await
        .expect("s1");
    assert_eq!(pool.list_sessions().await.len(), 1);

    let reaper = pool.start_idle_reaper(Duration::from_millis(50));
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert_eq!(
        pool.list_sessions().await.len(),
        0,
        "idle reaper should evict expired session"
    );

    let long_policy = McpSessionPolicy::with_idle_ttl_secs(60);
    let _ = pool
        .call_tool(
            "agent-1:a",
            stdio_options(None),
            long_policy.clone(),
            "bump",
            None,
        )
        .await
        .expect("a");
    let _ = pool
        .call_tool(
            "agent-2:b",
            stdio_options(None),
            long_policy.clone(),
            "bump",
            None,
        )
        .await
        .expect("b");
    assert_eq!(pool.evict_matching(|k| k.starts_with("agent-1:")).await, 1);
    let remaining = pool.list_sessions().await;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].session_key, "agent-2:b");

    pool.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), reaper).await;
    assert_eq!(pool.list_sessions().await.len(), 0);

    // Post-shutdown connects must fail closed with Disconnected.
    let err = pool
        .call_tool("agent-2:b", stdio_options(None), long_policy, "bump", None)
        .await
        .unwrap_err();
    assert!(matches!(err, McpError::Disconnected));
}

#[cfg(unix)]
#[tokio::test]
async fn dead_stdio_child_is_detected_pre_send_and_reconnected_transparently() {
    let pool = McpSessionPool::new();
    let policy = McpSessionPolicy::with_idle_ttl_secs(60);

    let first = pool
        .call_tool(
            "crash-key",
            stdio_options(None),
            policy.clone(),
            "bump",
            None,
        )
        .await
        .expect("first");
    let pid1 = first.structured_content.unwrap()["pid"].as_u64().unwrap();

    // Force-kill the pooled child externally while idle.
    let status = std::process::Command::new("kill")
        .args(["-9", &pid1.to_string()])
        .status()
        .expect("kill child");
    assert!(status.success());
    tokio::time::sleep(Duration::from_millis(120)).await;

    // Next call detects exited child before sending, evicts, reconnects a fresh PID, and succeeds.
    let second = pool
        .call_tool("crash-key", stdio_options(None), policy, "bump", None)
        .await
        .expect("reconnected");
    let sc2 = second.structured_content.unwrap();
    let pid2 = sc2["pid"].as_u64().unwrap();
    assert_ne!(pid1, pid2);
    assert_eq!(sc2["count"].as_u64(), Some(1));

    pool.shutdown().await;
}

#[tokio::test]
async fn pooled_events_are_single_flight_and_uncached_even_with_tools_caching() {
    let dir = tempfile::tempdir().unwrap();
    let spawn_log = dir.path().join("spawns.log");
    let pool = McpSessionPool::new();
    let policy = McpSessionPolicy::default();
    assert!(policy.cache_tools);

    let mut tasks = Vec::new();
    for _ in 0..2 {
        let pool = pool.clone();
        let options = stdio_options(Some(&spawn_log));
        let policy = policy.clone();
        tasks.push(tokio::spawn(async move {
            pool.list_events_page("events", options, policy, ListEventsParams::default())
                .await
                .unwrap()
        }));
    }

    let mut descriptions = Vec::new();
    for task in tasks {
        let page = task.await.unwrap();
        descriptions.push(page.events[0].description.clone().unwrap());
        assert_eq!(page.next_cursor.as_deref(), Some("page+/="));
    }
    descriptions.sort();
    assert_eq!(descriptions, ["hits=1", "hits=2"]);
    assert_eq!(
        std::fs::read_to_string(spawn_log).unwrap().lines().count(),
        1
    );
    assert_eq!(pool.list_sessions().await[0].reuse_count, 2);

    pool.shutdown().await;
}

#[tokio::test]
async fn pooled_events_walk_uses_next_cursor_and_distinguishes_the_page_limit() {
    let pool = McpSessionPool::new();
    let policy = McpSessionPolicy::default();
    let list = |max_pages| {
        pool.list_events(
            "events",
            stdio_options(None),
            policy.clone(),
            NonZeroUsize::new(max_pages).unwrap(),
        )
    };

    let capped = list(1).await.unwrap();
    assert_eq!(capped.events.len(), 1);
    assert_eq!(capped.events[0].name, "first");
    assert_eq!(capped.next_cursor.as_deref(), Some("page+/="));

    // Completing exactly at the limit is not a partial result.
    let complete = list(2).await.unwrap();
    let names: Vec<_> = complete
        .events
        .iter()
        .map(|event| event.name.as_str())
        .collect();
    assert_eq!(names, ["first", "second"]);
    assert_eq!(complete.next_cursor, None);
    assert_eq!(pool.list_sessions().await[0].reuse_count, 2);

    pool.shutdown().await;
}

#[tokio::test]
async fn pooled_events_reconnect_a_dead_idle_child_once_before_sending() {
    let dir = tempfile::tempdir().unwrap();
    let spawn_log = dir.path().join("spawns.log");
    let pool = McpSessionPool::new();
    let policy = McpSessionPolicy::default();
    let list = || {
        pool.list_events(
            "events",
            stdio_options(Some(&spawn_log)),
            policy.clone(),
            NonZeroUsize::new(2).unwrap(),
        )
    };

    list().await.unwrap();
    let first_pid = pool.list_sessions().await[0].child_pid.unwrap();
    assert!(std::process::Command::new("kill")
        .args(["-9", &first_pid.to_string()])
        .status()
        .unwrap()
        .success());
    // Let the idle child exit before the next request.
    tokio::time::sleep(Duration::from_millis(120)).await;

    let result = list().await.unwrap();
    assert_eq!(result.events[0].description.as_deref(), Some("hits=1"));
    let snapshots = pool.list_sessions().await;
    assert_ne!(snapshots[0].child_pid, Some(first_pid));
    assert_eq!(snapshots[0].reuse_count, 1);
    assert_eq!(
        std::fs::read_to_string(spawn_log).unwrap().lines().count(),
        2
    );

    pool.shutdown().await;
}

#[tokio::test]
async fn pooled_events_respect_exclusive_keys() {
    let pool = McpSessionPool::new();
    let policy = McpSessionPolicy {
        exclusive_keys: vec!["profile".into()],
        ..McpSessionPolicy::default()
    };
    pool.list_tools("owner", stdio_options(None), policy.clone())
        .await
        .unwrap();
    pool.list_events_page(
        "replacement",
        stdio_options(None),
        policy,
        ListEventsParams::default(),
    )
    .await
    .unwrap();
    let snapshots = pool.list_sessions().await;
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].session_key, "replacement");
    assert_eq!(snapshots[0].exclusive_keys, ["profile"]);

    pool.shutdown().await;
}

#[tokio::test]
async fn pooled_events_propagate_errors_without_replaying_sent_requests() {
    let dir = tempfile::tempdir().unwrap();
    let spawn_log = dir.path().join("spawns.log");
    let pool = McpSessionPool::new();
    let policy = McpSessionPolicy::default();
    let options = |spawn_log, flag: &str| {
        let mut options = stdio_options(spawn_log);
        let McpEndpoint::Stdio { env_overrides, .. } = &mut options.endpoint else {
            unreachable!("fixture is stdio");
        };
        env_overrides.insert(flag.into(), "1".into());
        options
    };
    assert_eq!(
        pool.list_events_page(
            "unsupported",
            options(None, "TEST_NO_EVENTS"),
            policy.clone(),
            ListEventsParams::default()
        )
        .await
        .unwrap_err(),
        McpError::UnsupportedCapability
    );
    assert!(pool.evict("unsupported").await);

    let disconnect_options = || options(Some(spawn_log.as_path()), "TEST_EVENTS_DISCONNECT");
    assert_eq!(
        pool.list_events_page(
            "events",
            disconnect_options(),
            policy.clone(),
            ListEventsParams {
                cursor: Some("bad-cursor".into()),
            },
        )
        .await
        .unwrap_err(),
        McpError::Protocol {
            json_rpc_code: Some(-32602)
        }
    );
    assert_eq!(pool.list_sessions().await[0].reuse_count, 0);
    assert_eq!(
        pool.list_events(
            "events",
            disconnect_options(),
            policy,
            NonZeroUsize::new(2).unwrap()
        )
        .await
        .unwrap_err(),
        McpError::Disconnected
    );
    assert!(pool.list_sessions().await.is_empty());
    assert_eq!(
        std::fs::read_to_string(spawn_log).unwrap().lines().count(),
        1
    );

    pool.shutdown().await;
}

#[tokio::test]
async fn streamable_http_session_pool_reuses_mcp_session_id_and_deletes_on_evict() {
    let init_hits = Arc::new(AtomicUsize::new(0));
    let call_hits = Arc::new(AtomicUsize::new(0));
    let delete_hits = Arc::new(AtomicUsize::new(0));

    let init_c = init_hits.clone();
    let call_c = call_hits.clone();
    let del_c = delete_hits.clone();

    let make_svc = make_service_fn(move |_| {
        let init_c = init_c.clone();
        let call_c = call_c.clone();
        let del_c = del_c.clone();
        async move {
            Ok::<_, Infallible>(service_fn(move |req: Request<Body>| {
                let init_c = init_c.clone();
                let call_c = call_c.clone();
                let del_c = del_c.clone();
                async move {
                    if req.method() == Method::DELETE {
                        del_c.fetch_add(1, Ordering::SeqCst);
                        return Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::NO_CONTENT)
                                .body(Body::empty())
                                .unwrap(),
                        );
                    }
                    let session_hdr = req
                        .headers()
                        .get("mcp-session-id")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    let bytes = hyper::body::to_bytes(req.into_body()).await.unwrap();
                    let body: Value = serde_json::from_slice(&bytes).unwrap();
                    let method = body["method"].as_str().unwrap_or_default();
                    let id = body.get("id").cloned().unwrap_or(json!(null));
                    let resp_body = match method {
                        "initialize" => {
                            init_c.fetch_add(1, Ordering::SeqCst);
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "protocolVersion": "2025-11-25",
                                    "capabilities": {
                                        "tools": {},
                                        "extensions": { "io.modelcontextprotocol/events": {} }
                                    },
                                    "serverInfo": { "name": "mock-http-mcp", "version": "1.0.0" }
                                }
                            })
                        }
                        "notifications/initialized" => {
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::ACCEPTED)
                                    .body(Body::empty())
                                    .unwrap(),
                            );
                        }
                        "tools/call" => {
                            let n = call_c.fetch_add(1, Ordering::SeqCst) + 1;
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "isError": false,
                                    "content": [{ "type": "text", "text": "ok" }],
                                    "structuredContent": {
                                        "call_num": n,
                                        "session_id": session_hdr
                                    }
                                }
                            })
                        }
                        "events/list" => {
                            assert_eq!(session_hdr.as_deref(), Some("http-sess-42"));
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "events": [{ "name": "updated" }] }
                            })
                        }
                        _ => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": "unknown" }
                        }),
                    };
                    let mut builder = Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/json");
                    if method == "initialize" {
                        builder = builder.header("mcp-session-id", "http-sess-42");
                    }
                    Ok::<_, Infallible>(builder.body(Body::from(resp_body.to_string())).unwrap())
                }
            }))
        }
    });

    let server = Server::bind(&([127, 0, 0, 1], 0).into()).serve(make_svc);
    let addr = server.local_addr();
    let srv_handle = tokio::spawn(async move {
        let _ = server.await;
    });

    let http_opts = || McpConnectOptions {
        endpoint: McpEndpoint::StreamableHttp {
            url: format!("http://{addr}/mcp"),
            auth: McpHttpAuth::Anonymous,
        },
        timeouts: McpTimeouts {
            connect: Duration::from_secs(5),
            request: Duration::from_secs(5),
            close: Duration::from_secs(2),
        },
    };

    let pool = McpSessionPool::new();
    let policy = McpSessionPolicy::with_idle_ttl_secs(60);

    let r1 = pool
        .call_tool("http-k", http_opts(), policy.clone(), "ping", None)
        .await
        .expect("call 1");
    let r2 = pool
        .call_tool("http-k", http_opts(), policy.clone(), "ping", None)
        .await
        .expect("call 2");
    let catalog = pool
        .list_events("http-k", http_opts(), policy, NonZeroUsize::MIN)
        .await
        .expect("list events");
    assert_eq!(catalog.events[0].name, "updated");
    assert_eq!(catalog.next_cursor, None);

    assert_eq!(
        init_hits.load(Ordering::SeqCst),
        1,
        "HTTP session must initialize only once"
    );
    assert_eq!(call_hits.load(Ordering::SeqCst), 2);
    assert_eq!(
        r1.structured_content.unwrap()["session_id"],
        json!("http-sess-42")
    );
    assert_eq!(
        r2.structured_content.unwrap()["session_id"],
        json!("http-sess-42")
    );

    assert!(pool.evict("http-k").await);
    assert_eq!(
        delete_hits.load(Ordering::SeqCst),
        1,
        "evict must send HTTP DELETE"
    );

    pool.shutdown().await;
    srv_handle.abort();
}
