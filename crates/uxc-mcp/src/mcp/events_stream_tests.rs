//! Concurrent `events/stream` subscriptions on one stdio connection, driven
//! by an in-process fake server that controls the exact order of frames.

use super::*;
use crate::testing::FakeStdioServer;
use crate::McpTimeouts;
use serde_json::json;
use std::time::Duration;

/// Upper bound for any wait, so a lost wake-up fails the test instead of
/// hanging it.
const WAIT: Duration = Duration::from_secs(5);

fn timeouts() -> McpTimeouts {
    McpTimeouts {
        connect: WAIT,
        request: WAIT,
        // The stand-in child ignores EOF; closing kills it after this budget.
        close: Duration::from_millis(200),
    }
}

fn params(name: &str, capacity: Option<usize>) -> StreamEventsParams {
    let mut params = StreamEventsParams::new(name);
    params.buffer_capacity = capacity;
    params
}

/// Wait for the `events/stream` request that opens `name`.
async fn stream_request(server: &FakeStdioServer, name: &str) -> i64 {
    let request = server.next_request().await;
    assert_eq!(request["method"], "events/stream");
    assert_eq!(request["params"]["name"], name);
    request["id"].as_i64().unwrap()
}

/// Open `name` and confirm it right away.
async fn open(
    client: &mut McpClient,
    server: &FakeStdioServer,
    name: &str,
    capacity: Option<usize>,
) -> (EventStream, i64) {
    open_with(client, server, name, capacity, |id| server.active(id)).await
}

/// Open `name` while `before_confirm` drives the server side. The request
/// is on the wire and registered when `before_confirm` runs.
async fn open_with(
    client: &mut McpClient,
    server: &FakeStdioServer,
    name: &str,
    capacity: Option<usize>,
    before_confirm: impl FnOnce(i64),
) -> (EventStream, i64) {
    let (stream, request_id) = tokio::time::timeout(WAIT, async {
        tokio::join!(client.open_event_stream(params(name, capacity)), async {
            let request_id = stream_request(server, name).await;
            before_confirm(request_id);
            request_id
        })
    })
    .await
    .expect("opening the stream hung");
    (stream.expect("opening the stream failed"), request_id)
}

async fn recv(stream: &mut EventStream) -> Option<EventStreamMessage> {
    tokio::time::timeout(WAIT, stream.recv())
        .await
        .expect("the stream reader hung")
}

async fn recv_active(stream: &mut EventStream) {
    assert!(
        matches!(recv(stream).await, Some(EventStreamMessage::Active { .. })),
        "expected the active confirmation"
    );
}

async fn recv_event(stream: &mut EventStream, expected: &str) {
    match recv(stream).await {
        Some(EventStreamMessage::Event(item)) => assert_eq!(item.event_id, expected),
        other => panic!("expected event {expected}, got {other:?}"),
    }
}

fn is_active(message: Option<EventStreamMessage>) -> bool {
    matches!(message, Some(EventStreamMessage::Active { .. }))
}

fn end_reason(message: Option<EventStreamMessage>) -> EventStreamEndReason {
    match message {
        Some(EventStreamMessage::Ended { reason }) => reason,
        other => panic!("expected Ended, got {other:?}"),
    }
}

async fn list_tools_while(
    client: &mut McpClient,
    server: &FakeStdioServer,
    around: impl FnOnce(i64),
) -> Vec<String> {
    let (result, ()) = tokio::join!(client.list_tools(), async {
        let request = server.next_request().await;
        assert_eq!(request["method"], "tools/list");
        around(request["id"].as_i64().unwrap());
    });
    result
        .expect("the regular request failed")
        .into_iter()
        .map(|tool| tool.name)
        .collect()
}

/// Assert that the client sends nothing more for a short while.
async fn expect_no_request(server: &FakeStdioServer) {
    assert!(
        tokio::time::timeout(Duration::from_millis(150), server.next_request())
            .await
            .is_err(),
        "the client sent an unexpected request"
    );
}

#[tokio::test]
async fn streams_on_one_connection_route_interleaved_traffic_and_cancel_alone() {
    let (mut client, server) = FakeStdioServer::connect(timeouts()).await.unwrap();
    let (mut a, a_id) = open(&mut client, &server, "a", None).await;
    let (mut b, b_id) = open(&mut client, &server, "b", None).await;
    recv_active(&mut a).await;
    recv_active(&mut b).await;

    // Both streams' events interleave with a regular request and response.
    let tools = list_tools_while(&mut client, &server, |request_id| {
        server.event(b_id, "b-1");
        server.respond(request_id, json!({"tools": [{"name": "one"}]}));
        server.event(a_id, "a-1");
        server.heartbeat(b_id, "b-cursor-1");
    })
    .await;
    assert_eq!(tools, ["one"]);
    recv_event(&mut a, "a-1").await;
    recv_event(&mut b, "b-1").await;
    assert!(matches!(
        recv(&mut b).await,
        Some(EventStreamMessage::Heartbeat { cursor }) if cursor.as_deref() == Some("b-cursor-1")
    ));

    // Cancelling A releases only A.
    a.close();
    let cancel = server.next_request().await;
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(cancel["params"]["requestId"], a_id);

    // A's late notifications reach neither B nor the newly opened C.
    let (mut c, _c_id) = open_with(&mut client, &server, "c", None, |c_id| {
        server.event(a_id, "a-late-1");
        server.event(c_id, "c-1");
        server.active(c_id);
    })
    .await;
    recv_event(&mut c, "c-1").await;
    assert!(is_active(recv(&mut c).await));
    server.event(a_id, "a-late-2");
    server.event(b_id, "b-2");
    recv_event(&mut b, "b-2").await;
    assert_eq!(client.dropped_event_notifications(), 2);

    c.close();
    b.close();
    client.close().await.unwrap();
}

#[tokio::test]
async fn notifications_that_arrive_before_the_confirmation_are_kept_in_order() {
    let (mut client, server) = FakeStdioServer::connect(timeouts()).await.unwrap();
    let (mut a, _a_id) = open(&mut client, &server, "a", None).await;
    recv_active(&mut a).await;

    // B's event and A's traffic arrive while B is still unconfirmed.
    let (mut b, _b_id) = open_with(&mut client, &server, "b", None, |b_id| {
        server.event(b_id, "b-early");
        server.event(_a_id, "a-1");
        server.active(b_id);
    })
    .await;
    recv_event(&mut a, "a-1").await;
    recv_event(&mut b, "b-early").await;
    assert!(is_active(recv(&mut b).await));

    assert_eq!(client.dropped_event_notifications(), 0);
    a.close();
    b.close();
    client.close().await.unwrap();
}

#[tokio::test]
async fn a_slow_stream_overflows_and_fails_without_blocking_others() {
    let (mut client, server) = FakeStdioServer::connect(timeouts()).await.unwrap();
    let (mut a, a_id) = open(&mut client, &server, "a", None).await;
    let (mut b, b_id) = open(&mut client, &server, "b", Some(2)).await;
    recv_active(&mut a).await;
    recv_active(&mut b).await;

    // Nobody reads B: the third event overflows its mailbox of two.
    server.event(b_id, "b-1");
    server.event(b_id, "b-2");
    server.event(b_id, "b-3");
    // The overflow cancelled B server-side; whatever arrives later is dropped.
    server.event(b_id, "b-4");
    server.event(a_id, "a-1");
    let tools = list_tools_while(&mut client, &server, |request_id| {
        server.event(b_id, "b-5");
        server.respond(request_id, json!({"tools": []}));
    })
    .await;
    assert!(tools.is_empty());
    let cancel = server.next_request().await;
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(cancel["params"]["requestId"], b_id);

    recv_event(&mut a, "a-1").await;
    recv_event(&mut b, "b-1").await;
    recv_event(&mut b, "b-2").await;
    assert_eq!(
        end_reason(recv(&mut b).await),
        EventStreamEndReason::Overflow
    );
    assert!(recv(&mut b).await.is_none());
    assert_eq!(client.dropped_event_notifications(), 2);
    assert_eq!(b.latest_cursor(), None);

    a.close();
    client.close().await.unwrap();
}

#[tokio::test]
async fn heartbeats_are_dropped_before_a_full_stream_overflows() {
    let (mut client, server) = FakeStdioServer::connect(timeouts()).await.unwrap();
    let (mut stream, id) = open(&mut client, &server, "a", Some(1)).await;
    recv_active(&mut stream).await;

    server.event(id, "a-1");
    for _ in 0..3 {
        server.heartbeat(id, "h");
    }
    recv_event(&mut stream, "a-1").await;
    // The heartbeats were dropped, and the stream is still open.
    assert!(
        tokio::time::timeout(Duration::from_millis(150), stream.recv())
            .await
            .is_err()
    );
    server.event(id, "a-2");
    recv_event(&mut stream, "a-2").await;
    assert_eq!(client.dropped_event_notifications(), 0);

    stream.close();
    client.close().await.unwrap();
}

#[tokio::test]
async fn events_notifications_without_a_live_subscription_are_dropped_and_counted() {
    let (mut client, server) = FakeStdioServer::connect(timeouts()).await.unwrap();
    let (mut a, a_id) = open(&mut client, &server, "a", None).await;
    let (mut b, b_id) = open(&mut client, &server, "b", None).await;
    recv_active(&mut a).await;
    recv_active(&mut b).await;

    let event = |params: Value| {
        json!({"jsonrpc": "2.0", "method": "notifications/events/event", "params": params})
            .to_string()
    };
    // No `_meta` at all.
    server.send(event(
        json!({"eventId": "orphan", "name": "reading", "data": {}}),
    ));
    // A subscription that was never opened.
    server.event(9999, "unknown");
    // An unrelated key inside `_meta`.
    server.send(event(json!({
        "eventId": "wrong-key", "name": "reading", "data": {},
        "_meta": {"subscriptionId": a_id}
    })));
    // Not an events notification: the subscription id is irrelevant and it
    // keeps flowing into the shared notification queue.
    server.send(
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/tools/list_changed",
            "params": {"_meta": {"io.modelcontextprotocol/subscriptionId": a_id}}
        })
        .to_string(),
    );
    server.event(a_id, "a-1");

    recv_event(&mut a, "a-1").await;
    assert!(client.drain_tools_list_changed().await);
    assert_eq!(client.dropped_event_notifications(), 3);

    // A closed subscription counts as unknown.
    a.close();
    server.next_request().await;
    server.event(a_id, "after-close");
    server.event(b_id, "b-1");
    recv_event(&mut b, "b-1").await;
    assert_eq!(client.dropped_event_notifications(), 4);

    b.close();
    client.close().await.unwrap();
}

#[tokio::test]
async fn a_server_disconnect_ends_every_open_stream() {
    let (mut client, server) = FakeStdioServer::connect(timeouts()).await.unwrap();
    let (mut a, _a_id) = open(&mut client, &server, "a", None).await;
    let (mut b, _b_id) = open(&mut client, &server, "b", None).await;
    recv_active(&mut a).await;
    recv_active(&mut b).await;

    server.disconnect();
    assert_eq!(
        end_reason(recv(&mut a).await),
        EventStreamEndReason::Disconnected
    );
    assert_eq!(
        end_reason(recv(&mut b).await),
        EventStreamEndReason::Disconnected
    );
    assert!(recv(&mut a).await.is_none());
    assert!(recv(&mut b).await.is_none());

    client.close().await.unwrap();
}

#[tokio::test]
async fn closing_the_client_ends_its_open_streams() {
    let (mut client, server) = FakeStdioServer::connect(timeouts()).await.unwrap();
    let (mut stream, id) = open(&mut client, &server, "a", None).await;
    recv_active(&mut stream).await;
    server.event(id, "a-1");
    // The reader routes lines in order, so a later response proves the event
    // is already buffered for the stream when the client closes.
    let tools = list_tools_while(&mut client, &server, |request_id| {
        server.respond(request_id, json!({"tools": []}));
    })
    .await;
    assert!(tools.is_empty());

    client.close().await.unwrap();
    // Frames buffered before the end are delivered first.
    recv_event(&mut stream, "a-1").await;
    assert_eq!(
        end_reason(recv(&mut stream).await),
        EventStreamEndReason::Disconnected
    );
    assert!(recv(&mut stream).await.is_none());
}

#[tokio::test]
async fn a_rejected_open_surfaces_the_rpc_error_and_leaves_the_client_usable() {
    let (mut client, server) = FakeStdioServer::connect(timeouts()).await.unwrap();

    let error = tokio::time::timeout(WAIT, async {
        tokio::join!(client.open_event_stream(params("bad", None)), async {
            let request_id = stream_request(&server, "bad").await;
            server.respond_error(request_id, -32000, "unknown event");
        })
    })
    .await
    .expect("opening the stream hung")
    .0
    .expect_err("the server rejected the subscription");
    assert_eq!(error.json_rpc_code(), Some(-32000));
    // The untrusted message is kept for an explicit read only.
    assert_eq!(error.stream_rejection_message(), Some("unknown event"));
    assert!(!format!("{error} {error:?}").contains("unknown event"));
    assert!(client.is_usable());
    // The request is already over; there is nothing to cancel.
    expect_no_request(&server).await;

    let (mut stream, id) = open(&mut client, &server, "good", None).await;
    recv_active(&mut stream).await;
    server.event(id, "good-1");
    recv_event(&mut stream, "good-1").await;

    stream.close();
    client.close().await.unwrap();
}

/// A credential-shaped value that must never reach `Display` or `Debug`.
const SYNTHETIC_CREDENTIAL: &str = "sk-test-SYNTHETIC_CREDENTIAL_526";

/// Open `name` and answer it with the JSON-RPC `error` before the active
/// confirmation.
async fn rejected_open(
    client: &mut McpClient,
    server: &FakeStdioServer,
    name: &str,
    error: Value,
) -> McpError {
    tokio::time::timeout(WAIT, async {
        tokio::join!(client.open_event_stream(params(name, None)), async {
            let request_id = stream_request(server, name).await;
            server.send(json!({"jsonrpc": "2.0", "id": request_id, "error": error}).to_string());
        })
    })
    .await
    .expect("opening the stream hung")
    .0
    .expect_err("the server rejected the subscription")
}

fn assert_message_is_not_printed(error: &McpError) {
    assert!(
        !format!("{error} {error:?}").contains(SYNTHETIC_CREDENTIAL),
        "the server message leaked through Display or Debug"
    );
    assert!(std::error::Error::source(error).is_none());
}

#[tokio::test]
async fn a_rejection_before_the_confirmation_keeps_its_message_for_an_explicit_read_only() {
    let (mut client, server) = FakeStdioServer::connect(timeouts()).await.unwrap();
    let message = format!("upstream rejected api_key={SYNTHETIC_CREDENTIAL}");

    // A contract v1 rejection is still classified from `error.data`.
    let structured = rejected_open(
        &mut client,
        &server,
        "structured",
        json!({
            "code": 853000,
            "message": message,
            "data": {
                "schemaVersion": 1,
                "code": "AUTHENTICATION_FAILED",
                "scope": "host",
                "retryable": false
            }
        }),
    )
    .await;
    assert!(matches!(structured, McpError::Remote(_)));
    assert_eq!(structured.json_rpc_code(), Some(853000));
    assert_eq!(
        structured.remote_category(&["AUTHENTICATION_FAILED"]),
        Some("AUTHENTICATION_FAILED")
    );
    assert_eq!(
        structured
            .structured_remote_error()
            .map(|error| error.scope),
        Some(crate::McpRemoteErrorScope::Host)
    );
    assert_eq!(
        structured.stream_rejection_message(),
        Some(message.as_str())
    );
    assert_message_is_not_printed(&structured);

    // A plain JSON-RPC rejection is still `Protocol` with its code.
    let plain = rejected_open(
        &mut client,
        &server,
        "plain",
        json!({"code": -32000, "message": message}),
    )
    .await;
    assert!(matches!(
        plain,
        McpError::Protocol {
            json_rpc_code: Some(-32000),
            ..
        }
    ));
    assert_eq!(plain.stream_rejection_message(), Some(message.as_str()));
    assert_message_is_not_printed(&plain);

    // An empty server message stays empty.
    let empty = rejected_open(
        &mut client,
        &server,
        "empty",
        json!({"code": -32000, "message": ""}),
    )
    .await;
    assert_eq!(empty.stream_rejection_message(), Some(""));

    // Rejections of regular requests keep the existing redaction.
    let rejected = tokio::time::timeout(WAIT, async {
        tokio::join!(client.list_tools(), async {
            let request = server.next_request().await;
            server.respond_error(request["id"].as_i64().unwrap(), -32000, &message);
        })
    })
    .await
    .expect("the request hung")
    .0
    .expect_err("the server rejected the request");
    assert_eq!(rejected.stream_rejection_message(), None);
    assert_message_is_not_printed(&rejected);

    client.close().await.unwrap();
}

#[tokio::test]
async fn a_final_error_response_ends_only_its_own_stream() {
    let (mut client, server) = FakeStdioServer::connect(timeouts()).await.unwrap();
    let (mut a, a_id) = open(&mut client, &server, "a", None).await;
    let (mut b, b_id) = open(&mut client, &server, "b", None).await;
    recv_active(&mut a).await;
    recv_active(&mut b).await;

    server.event(b_id, "b-1");
    server.respond_error(a_id, -32001, "stream failed");
    server.event(b_id, "b-2");
    assert_eq!(
        end_reason(recv(&mut a).await),
        EventStreamEndReason::Rejected {
            code: -32001,
            message: "stream failed".to_owned(),
            data: None,
        }
    );
    assert!(recv(&mut a).await.is_none());
    recv_event(&mut b, "b-1").await;
    recv_event(&mut b, "b-2").await;
    server.event(b_id, "b-3");
    recv_event(&mut b, "b-3").await;

    b.close();
    client.close().await.unwrap();
}

#[tokio::test]
async fn a_per_occurrence_error_keeps_the_stream_active() {
    let (mut client, server) = FakeStdioServer::connect(timeouts()).await.unwrap();
    let (mut stream, id) = open(&mut client, &server, "a", None).await;
    recv_active(&mut stream).await;

    server.notify(
        id,
        "notifications/events/error",
        json!({"error": {"code": 7, "message": "try later"}}),
    );
    server.event(id, "a-1");
    match recv(&mut stream).await {
        Some(EventStreamMessage::Error {
            code,
            message,
            data,
        }) => {
            assert_eq!(code, 7);
            assert_eq!(message, "try later");
            assert_eq!(data, None);
        }
        other => panic!("expected Error, got {other:?}"),
    }
    recv_event(&mut stream, "a-1").await;

    stream.close();
    client.close().await.unwrap();
}

#[tokio::test]
async fn closing_cancels_a_live_stream_once_and_an_ended_stream_not_at_all() {
    let (mut client, server) = FakeStdioServer::connect(timeouts()).await.unwrap();
    let (mut ended, ended_id) = open(&mut client, &server, "ended", None).await;
    let (mut live, live_id) = open(&mut client, &server, "live", None).await;
    recv_active(&mut ended).await;
    recv_active(&mut live).await;

    server.respond(ended_id, json!({}));
    assert!(matches!(
        recv(&mut ended).await,
        Some(EventStreamMessage::Terminated)
    ));
    assert!(recv(&mut ended).await.is_none());
    // The server already finished this request: closing sends nothing.
    ended.close();
    expect_no_request(&server).await;

    live.close();
    let cancel = server.next_request().await;
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(cancel["params"]["requestId"], live_id);
    // Dropping after an explicit close does not cancel twice.
    expect_no_request(&server).await;

    client.close().await.unwrap();
}

#[tokio::test]
async fn a_terminated_notification_ends_the_stream_once_without_cancelling() {
    let (mut client, server) = FakeStdioServer::connect(timeouts()).await.unwrap();
    let (mut a, a_id) = open(&mut client, &server, "a", None).await;
    let (mut b, b_id) = open(&mut client, &server, "b", None).await;
    recv_active(&mut a).await;
    recv_active(&mut b).await;

    // A frame buffered before the termination is delivered first.
    server.event(a_id, "a-1");
    server.notify(a_id, "notifications/events/terminated", json!({}));
    // Whatever the server sends for A afterwards finds no stream: neither
    // late notifications nor the final response.
    server.event(a_id, "a-late");
    server.respond(a_id, json!({}));
    server.event(b_id, "b-1");

    recv_event(&mut a, "a-1").await;
    assert!(matches!(
        recv(&mut a).await,
        Some(EventStreamMessage::Terminated)
    ));
    assert!(recv(&mut a).await.is_none());
    recv_event(&mut b, "b-1").await;
    assert_eq!(client.dropped_event_notifications(), 1);

    // Closing after the termination has nothing left to cancel.
    a.close();
    expect_no_request(&server).await;
    b.close();
    let cancel = server.next_request().await;
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(cancel["params"]["requestId"], b_id);

    client.close().await.unwrap();
}

#[tokio::test]
async fn a_terminated_notification_is_not_mailbox_data_and_never_overflows() {
    let (mut client, server) = FakeStdioServer::connect(timeouts()).await.unwrap();
    let (mut stream, id) = open(&mut client, &server, "a", Some(1)).await;
    recv_active(&mut stream).await;

    // Nobody reads: the mailbox of one is full when the termination arrives.
    server.event(id, "a-1");
    server.notify(id, "notifications/events/terminated", json!({}));
    recv_event(&mut stream, "a-1").await;
    assert!(matches!(
        recv(&mut stream).await,
        Some(EventStreamMessage::Terminated)
    ));
    assert!(recv(&mut stream).await.is_none());
    expect_no_request(&server).await;

    client.close().await.unwrap();
}

#[tokio::test]
async fn a_termination_before_the_confirmation_fails_the_open_without_cancelling() {
    let (mut client, server) = FakeStdioServer::connect(timeouts()).await.unwrap();

    let error = tokio::time::timeout(WAIT, async {
        tokio::join!(client.open_event_stream(params("gone", None)), async {
            let request_id = stream_request(&server, "gone").await;
            server.event(request_id, "early");
            server.notify(request_id, "notifications/events/terminated", json!({}));
        })
    })
    .await
    .expect("opening the stream hung")
    .0
    .expect_err("the server terminated the subscription before confirming it");
    // The subscription closed within the budget; this is neither a timeout
    // nor a disconnect.
    assert_eq!(
        error,
        McpError::Protocol {
            json_rpc_code: None,
            message: None
        }
    );
    // Only a rejection carries a server message.
    assert_eq!(error.stream_rejection_message(), None);
    assert!(client.is_usable());
    // The server already ended the request: nothing is cancelled.
    expect_no_request(&server).await;

    client.close().await.unwrap();
}
