//! SEP-3415 `events/stream` push subscriptions for the embedded client.

use super::events::EventItem;
use super::{McpClient, McpError, Session};
use crate::error::McpRemoteFailure;
use crate::stream_router::{RoutedStream, StreamEnd, StreamFrame};
use crate::types::{events_client_capabilities as client_capabilities, JsonRpcNotification};
use serde_json::{Map, Value};
use std::collections::VecDeque;

/// Default number of frames buffered for one open push subscription.
pub const DEFAULT_EVENT_STREAM_BUFFER_CAPACITY: usize = 256;

/// Parameters for opening one push subscription.
#[derive(Debug, Clone)]
pub struct StreamEventsParams {
    /// Name of an event descriptor whose `delivery` includes `"stream"`.
    pub name: String,
    /// Optional server-defined subscription arguments.
    pub arguments: Map<String, Value>,
    /// Resume checkpoint, or `None` to start from now.
    pub cursor: Option<String>,
    /// Optional server-defined replay window in milliseconds.
    pub max_age_ms: Option<u64>,
    /// Suggested heartbeat interval in milliseconds; the server's grant is
    /// reported by [`EventStreamMessage::Active`].
    pub heartbeat_ms: Option<u64>,
    /// Client-side mailbox size in frames, or `None` for
    /// [`DEFAULT_EVENT_STREAM_BUFFER_CAPACITY`]. The minimum is 1. Never sent
    /// to the server.
    pub buffer_capacity: Option<usize>,
}

impl StreamEventsParams {
    /// Start with no arguments, cursor, or limits.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            arguments: Map::new(),
            cursor: None,
            max_age_ms: None,
            heartbeat_ms: None,
            buffer_capacity: None,
        }
    }

    /// Bound this subscription's mailbox to `capacity` frames. When the
    /// mailbox is full, heartbeats are dropped and any other frame ends the
    /// stream with [`EventStreamEndReason::Overflow`]. A capacity below 1
    /// holds one frame.
    pub fn with_buffer_capacity(mut self, capacity: usize) -> Self {
        self.buffer_capacity = Some(capacity);
        self
    }
}

/// One message from an open push stream. All server-supplied fields are
/// untrusted.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum EventStreamMessage {
    /// Subscription confirmation: the server granted this heartbeat interval
    /// and, on a resumed subscription with a gap, may report `truncated`.
    Active {
        /// Cursor after this confirmation, if the event type supports replay.
        cursor: Option<String>,
        /// Server reports a gap or omitted history.
        truncated: bool,
        /// Granted heartbeat interval in milliseconds.
        heartbeat_ms: Option<u64>,
    },
    /// One event occurrence.
    Event(EventItem),
    /// Keepalive carrying the position the server has checked up to.
    Heartbeat {
        /// Current cursor, or `None` when the event type has no replay.
        cursor: Option<String>,
    },
    /// Recoverable per-occurrence failure; the subscription stays active.
    Error {
        /// JSON-RPC error code.
        code: i64,
        /// Untrusted error message.
        message: String,
        /// Optional untrusted error data.
        data: Option<Value>,
    },
    /// The server ended the subscription: `notifications/events/terminated`
    /// or the final `events/stream` response.
    Terminated,
    /// The subscription ended without a normal server termination. Frames
    /// buffered before the end are delivered first.
    Ended {
        /// Why the subscription ended.
        reason: EventStreamEndReason,
    },
}

/// Why a push subscription ended without a server termination.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum EventStreamEndReason {
    /// The connection or the response ended without a final
    /// `events/stream` result, so the server-side subscription state is
    /// unknown.
    Disconnected,
    /// The reader fell behind: the bounded mailbox overflowed and events
    /// were lost.
    Overflow,
    /// The server ended the subscription with a JSON-RPC error response.
    Rejected {
        /// JSON-RPC error code.
        code: i64,
        /// Untrusted error message.
        message: String,
        /// Optional untrusted error data.
        data: Option<Value>,
    },
}

/// One open push subscription. Read it with [`EventStream::recv`] without
/// holding the client; other streams and requests on the same connection keep
/// working while this one is idle, slow, or closed.
///
/// Dropping the stream cancels the subscription, as does [`EventStream::close`].
/// After [`EventStreamMessage::Terminated`] or
/// [`EventStreamMessage::Ended`] was read, `recv` returns `None` and closing
/// or dropping the stream sends nothing to the server.
#[derive(Debug)]
pub struct EventStream {
    stream: RoutedStream,
    /// Frames observed while waiting for the active confirmation.
    prefetch: VecDeque<EventStreamMessage>,
    /// Latest cursor delivered on this stream; use it to resume after a
    /// disconnect.
    cursor: Option<String>,
    done: bool,
}

impl EventStream {
    /// Wait for the next message. Buffered messages are delivered in arrival
    /// order, then `Terminated` or `Ended` exactly once, then `None`.
    pub async fn recv(&mut self) -> Option<EventStreamMessage> {
        if let Some(message) = self.prefetch.pop_front() {
            return Some(message);
        }
        if self.done {
            return None;
        }
        loop {
            match self.stream.recv().await {
                Some(StreamFrame::Event(notification)) => {
                    if let Some(message) = decode_event_notification(&notification) {
                        self.observe(&message);
                        // The router ends the stream on a termination before
                        // it reaches this frame; `done` keeps the contract
                        // even if one arrives here.
                        if matches!(message, EventStreamMessage::Terminated) {
                            self.done = true;
                        }
                        return Some(message);
                    }
                }
                Some(StreamFrame::Ended(end)) => {
                    self.done = true;
                    return Some(ended_message(&end));
                }
                None => {
                    self.done = true;
                    return None;
                }
            }
        }
    }

    /// Latest cursor delivered on this stream, for reconnection. `None` when
    /// the event type does not support replay or nothing was observed yet.
    pub fn latest_cursor(&self) -> Option<&str> {
        self.cursor.as_deref()
    }

    /// Cancel the subscription: `notifications/cancelled` on stdio, an
    /// aborted response on Streamable HTTP. Late notifications for it are
    /// dropped by the connection reader.
    pub fn close(self) {
        self.stream.close();
    }

    fn observe(&mut self, message: &EventStreamMessage) {
        let cursor = match message {
            EventStreamMessage::Active { cursor, .. }
            | EventStreamMessage::Heartbeat { cursor } => cursor.clone(),
            EventStreamMessage::Event(EventItem {
                cursor: Some(cursor),
                ..
            }) => Some(cursor.clone()),
            _ => None,
        };
        if let Some(cursor) = cursor {
            self.cursor = Some(cursor);
        }
    }
}

impl McpClient {
    /// Open a push subscription with `events/stream`, if the server
    /// advertised the Events extension, and wait for the initial
    /// `notifications/events/active` confirmation.
    ///
    /// The request budget covers only the opening. The stream itself is
    /// long-lived and heartbeats are the liveness signal, so no request
    /// timeout is applied to its lifetime. Any number of streams may be open
    /// on one client; each is routed by its subscription id and buffered on
    /// its own, so a slow reader never blocks another stream or a request.
    /// After an end, resume by opening a new stream with
    /// [`EventStream::latest_cursor`].
    pub async fn open_event_stream(
        &mut self,
        params: StreamEventsParams,
    ) -> Result<EventStream, McpError> {
        let budget = self.start_request()?;
        self.usable = true;
        if !self.discovery.capabilities.events {
            return Err(McpError::UnsupportedCapability);
        }
        let capacity = params
            .buffer_capacity
            .unwrap_or(DEFAULT_EVENT_STREAM_BUFFER_CAPACITY);
        let mut request = Map::new();
        request.insert("name".to_owned(), Value::String(params.name));
        request.insert("arguments".to_owned(), Value::Object(params.arguments));
        match params.cursor {
            Some(cursor) => {
                request.insert("cursor".to_owned(), Value::String(cursor));
            }
            None => {
                request.insert("cursor".to_owned(), Value::Null);
            }
        }
        if let Some(age) = params.max_age_ms {
            request.insert("maxAgeMs".to_owned(), Value::from(age));
        }
        if let Some(heartbeat) = params.heartbeat_ms {
            request.insert("heartbeatMs".to_owned(), Value::from(heartbeat));
        }
        let capabilities = client_capabilities();
        let params_value = Value::Object(request);

        let routed = match &mut self.session {
            Session::Stdio(transport) => {
                transport
                    .start_event_stream(params_value, &capabilities, capacity)
                    .await
            }
            Session::Http(transport) => {
                transport
                    .start_event_stream(params_value, &capabilities, capacity)
                    .await
            }
        }
        .map_err(McpError::from_transport)?;
        let mut stream = EventStream {
            stream: routed,
            prefetch: VecDeque::new(),
            cursor: None,
            done: false,
        };

        // Wait for the initial active confirmation within the opening budget.
        // Frames that arrive before it are set aside and handed to the caller
        // first, in arrival order. They must not go back into `prefetch`,
        // which `recv` drains before the stream: that would hand the same
        // frame back forever and never reach the confirmation.
        let confirmation = tokio::time::timeout(budget, async {
            let mut early = VecDeque::new();
            loop {
                let Some(message) = stream.recv().await else {
                    return Err(closed_before_active());
                };
                match message {
                    EventStreamMessage::Active { .. } => {
                        early.push_back(message);
                        return Ok(early);
                    }
                    EventStreamMessage::Terminated => return Err(closed_before_active()),
                    EventStreamMessage::Ended { reason } => return Err(end_to_error(&reason)),
                    message => early.push_back(message),
                }
            }
        })
        .await;
        match confirmation {
            Ok(Ok(early)) => {
                stream.prefetch = early;
                Ok(stream)
            }
            Ok(Err(error)) => {
                stream.close();
                Err(error)
            }
            Err(_) => {
                // The pending `events/stream` request may stay alive
                // server-side; closing the stream cancels it so the server
                // can release it.
                stream.close();
                Err(McpError::Timeout)
            }
        }
    }

    /// Events notifications dropped on this connection because their
    /// subscription id was missing, unknown or already closed.
    pub fn dropped_event_notifications(&self) -> u64 {
        match &self.session {
            Session::Stdio(transport) => transport.dropped_event_notifications(),
            Session::Http(transport) => transport.dropped_event_notifications(),
        }
    }
}

fn closed_before_active() -> McpError {
    McpError::from_transport(anyhow::anyhow!(
        "events/stream closed before the active confirmation"
    ))
}

fn end_to_error(reason: &EventStreamEndReason) -> McpError {
    match reason {
        EventStreamEndReason::Disconnected => McpError::Disconnected,
        EventStreamEndReason::Overflow => McpError::from_transport(anyhow::anyhow!(
            "events/stream buffer overflowed before the active confirmation"
        )),
        EventStreamEndReason::Rejected {
            code,
            message,
            data,
            ..
        } => McpError::from_transport(
            McpRemoteFailure::rpc(*code, data.as_ref(), None)
                .with_stream_rejection_message(message)
                .into(),
        ),
    }
}

fn ended_message(end: &StreamEnd) -> EventStreamMessage {
    match end {
        StreamEnd::Terminated => EventStreamMessage::Terminated,
        StreamEnd::Response(response) => match &response.error {
            None => EventStreamMessage::Terminated,
            Some(error) => EventStreamMessage::Ended {
                reason: EventStreamEndReason::Rejected {
                    code: error.code,
                    message: error.message.clone(),
                    data: error.data.clone(),
                },
            },
        },
        StreamEnd::Disconnected => EventStreamMessage::Ended {
            reason: EventStreamEndReason::Disconnected,
        },
        StreamEnd::Overflow => EventStreamMessage::Ended {
            reason: EventStreamEndReason::Overflow,
        },
    }
}

#[cfg(all(test, unix))]
#[path = "events_stream_tests.rs"]
mod multiplex_tests;

/// Convert a `notifications/events/*` message to the public enum. Returns
/// `None` for other methods and for malformed events.
fn decode_event_notification(notification: &JsonRpcNotification) -> Option<EventStreamMessage> {
    let params = notification.params.as_ref()?;
    let cursor = || {
        params
            .get("cursor")
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    match notification.method.as_str() {
        "notifications/events/active" => Some(EventStreamMessage::Active {
            cursor: cursor(),
            truncated: params
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            heartbeat_ms: params.get("heartbeatMs").and_then(Value::as_u64),
        }),
        "notifications/events/event" => serde_json::from_value::<EventItem>(params.clone())
            .ok()
            .map(EventStreamMessage::Event),
        "notifications/events/heartbeat" => {
            Some(EventStreamMessage::Heartbeat { cursor: cursor() })
        }
        "notifications/events/error" => {
            let error = params.get("error")?;
            Some(EventStreamMessage::Error {
                code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                data: error.get("data").cloned(),
            })
        }
        "notifications/events/terminated" => Some(EventStreamMessage::Terminated),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event_notification(item: Value) -> JsonRpcNotification {
        serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "method": "notifications/events/event",
            "params": item,
        }))
        .unwrap()
    }

    fn decoded_event(item: Value) -> EventItem {
        let notification = event_notification(item);
        match decode_event_notification(&notification).unwrap() {
            EventStreamMessage::Event(event) => event,
            other => panic!("expected Event, got {other:?}"),
        }
    }

    #[test]
    fn push_preserves_entity_and_operation_keys() {
        let item = decoded_event(json!({
            "eventId": "reading-9",
            "name": "reading",
            "data": {"value": 7},
            "cursor": "stream-2",
            "_meta": {"io.modelcontextprotocol/subscriptionId": 3},
            "entityKey": "example:comment:42",
            "operationKey": "example:comment:42:created",
        }));
        assert_eq!(item.entity_key.as_deref(), Some("example:comment:42"));
        assert_eq!(
            item.operation_key.as_deref(),
            Some("example:comment:42:created")
        );
        assert_eq!(item.event_id, "reading-9");
        assert_eq!(item.cursor.as_deref(), Some("stream-2"));
        assert_eq!(item.data, json!({"value": 7}));

        let wire = serde_json::to_value(&item).unwrap();
        assert_eq!(wire["entityKey"], "example:comment:42");
        assert_eq!(wire["operationKey"], "example:comment:42:created");
        assert_eq!(wire["eventId"], "reading-9");
        assert_eq!(wire["cursor"], "stream-2");
        assert_eq!(wire["data"], json!({"value": 7}));
    }

    #[test]
    fn push_keeps_missing_or_partial_identity_keys_absent() {
        for (identity, entity, operation) in [
            (json!({}), None, None),
            (
                json!({"entityKey": "example:comment:42"}),
                Some("example:comment:42"),
                None,
            ),
            (
                json!({"operationKey": "example:comment:42:created"}),
                None,
                Some("example:comment:42:created"),
            ),
        ] {
            let mut params = json!({
                "eventId": "reading-9",
                "name": "reading",
                "data": {"value": 7},
                "_meta": {"io.modelcontextprotocol/subscriptionId": 3},
            });
            if let Value::Object(identity) = identity {
                params.as_object_mut().unwrap().extend(identity);
            }
            let item = decoded_event(params);
            assert_eq!(item.entity_key.as_deref(), entity);
            assert_eq!(item.operation_key.as_deref(), operation);
            assert_eq!(item.event_id, "reading-9");

            let wire = serde_json::to_value(&item).unwrap();
            match entity {
                Some(value) => assert_eq!(wire["entityKey"], value),
                None => assert!(wire.get("entityKey").is_none()),
            }
            match operation {
                Some(value) => assert_eq!(wire["operationKey"], value),
                None => assert!(wire.get("operationKey").is_none()),
            }
        }
    }

    #[test]
    fn server_error_response_ends_the_stream_as_rejected() {
        let response = serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "error": {"code": -32000, "message": "unknown event", "data": {"k": 1}}
        }))
        .unwrap();
        assert_eq!(
            end_reason(ended_message(&StreamEnd::Response(response))),
            EventStreamEndReason::Rejected {
                code: -32000,
                message: "unknown event".to_owned(),
                data: Some(json!({"k": 1})),
            }
        );
        let ok = serde_json::from_value(json!({"jsonrpc": "2.0", "id": 4, "result": {}})).unwrap();
        assert!(matches!(
            ended_message(&StreamEnd::Response(ok)),
            EventStreamMessage::Terminated
        ));
        assert!(matches!(
            ended_message(&StreamEnd::Terminated),
            EventStreamMessage::Terminated
        ));
        assert_eq!(
            end_reason(ended_message(&StreamEnd::Overflow)),
            EventStreamEndReason::Overflow
        );
        assert_eq!(
            end_reason(ended_message(&StreamEnd::Disconnected)),
            EventStreamEndReason::Disconnected
        );
    }

    fn end_reason(message: EventStreamMessage) -> EventStreamEndReason {
        match message {
            EventStreamMessage::Ended { reason } => reason,
            other => panic!("expected Ended, got {other:?}"),
        }
    }
}
