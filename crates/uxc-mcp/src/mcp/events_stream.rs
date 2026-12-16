//! SEP-3415 `events/stream` push subscriptions for the embedded client.

use super::events::EventItem;
use super::{McpClient, McpError, Session};
use crate::http_transport::{HttpEventStream, HttpEventStreamFrame};
use crate::types::{
    events_client_capabilities as client_capabilities, JsonRpcNotification, RequestId,
};
use serde_json::{Map, Value};
use std::collections::VecDeque;
use std::time::Duration;

/// How long the stdio notification loop sleeps between polls.
const STDIO_POLL_INTERVAL: Duration = Duration::from_millis(10);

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
        }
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
    /// The server ended the subscription.
    Terminated,
}

/// Opaque token for one open push subscription. Pass it back to
/// [`McpClient::next_event_message`] and [`McpClient::close_event_stream`].
#[derive(Debug)]
pub struct EventStreamHandle {
    id: u64,
    /// Latest observed cursor; use it to resume after a disconnect.
    cursor: Option<String>,
}

impl EventStreamHandle {
    /// Latest cursor observed on this stream, for reconnection. `None` when
    /// the event type does not support replay or nothing was observed yet.
    pub fn latest_cursor(&self) -> Option<&str> {
        self.cursor.as_deref()
    }
}

pub(super) struct StreamState {
    /// Token of the handle this state belongs to, for ownership checks.
    token: u64,
    request_id: RequestId,
    pending: VecDeque<EventStreamMessage>,
    terminated: bool,
    /// HTTP push stream, when the session is Streamable HTTP.
    http: Option<HttpEventStream>,
}

impl McpClient {
    /// Open a push subscription with `events/stream`, if the server
    /// advertised the Events extension, and wait for the initial
    /// `notifications/events/active` confirmation.
    ///
    /// The request budget covers only the opening. The stream itself is
    /// long-lived and heartbeats are the liveness signal, so no request
    /// timeout is applied to its lifetime. After a disconnect the caller
    /// resumes by opening a new stream with
    /// [`EventStreamHandle::latest_cursor`].
    pub async fn open_event_stream(
        &mut self,
        params: StreamEventsParams,
    ) -> Result<EventStreamHandle, McpError> {
        let budget = self.start_request()?;
        self.usable = true;
        if !self.discovery.capabilities.events {
            return Err(McpError::UnsupportedCapability);
        }
        if self.stream_state.is_some() {
            return Err(McpError::Configuration);
        }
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

        let state = match &mut self.session {
            Session::Stdio(transport) => {
                let request_id = transport
                    .start_event_stream(params_value, &capabilities)
                    .await
                    .map_err(McpError::from_transport)?;
                StreamState {
                    token: 0,
                    request_id,
                    pending: VecDeque::new(),
                    terminated: false,
                    http: None,
                }
            }
            Session::Http(transport) => {
                let stream = transport
                    .start_event_stream(params_value, &capabilities)
                    .await
                    .map_err(McpError::from_transport)?;
                let request_id = stream.request_id().clone();
                StreamState {
                    token: 0,
                    request_id,
                    pending: VecDeque::new(),
                    terminated: false,
                    http: Some(stream),
                }
            }
        };
        self.stream_state = Some(state);

        // Wait for the initial active confirmation within the opening budget.
        let confirmation = tokio::time::timeout(budget, async {
            loop {
                let frame = self.next_stream_frame_raw().await?;
                match frame {
                    EventStreamMessage::Active { .. } | EventStreamMessage::Terminated => {
                        self.push_stream_pending(frame);
                        return Some(());
                    }
                    other => self.push_stream_pending(other),
                }
            }
        })
        .await
        .map_err(|_| McpError::Timeout);

        if confirmation.is_err() {
            self.close_event_stream_state();
            // For stdio sessions the pending `events/stream` request stays
            // alive server-side; send `notifications/cancelled` so the server
            // can release it instead of waiting for the next poll.
            if let Session::Stdio(transport) = &mut self.session {
                if let Err(err) = transport
                    .cancel_event_stream("event stream open timed out")
                    .await
                {
                    tracing::debug!(error = %err, "Failed to cancel stdio event stream after timeout");
                }
            }
            return Err(McpError::Timeout);
        }
        if self
            .stream_state
            .as_ref()
            .is_none_or(|state| state.terminated)
        {
            // The server closed or errored the stream before confirming.
            self.close_event_stream_state();
            return Err(McpError::from_transport(anyhow::anyhow!(
                "events/stream closed before the active confirmation"
            )));
        }

        let id = self.next_stream_token;
        self.next_stream_token += 1;
        if let Some(state) = self.stream_state.as_mut() {
            state.token = id;
        }
        Ok(EventStreamHandle { id, cursor: None })
    }

    /// Wait for the next message on an open push stream. Returns `None` once
    /// the stream has ended; `Terminated` is delivered before `None`.
    ///
    /// On stdio this polls the child's buffered notifications; on HTTP it
    /// awaits frames from the routed SSE reader.
    pub async fn next_event_message(
        &mut self,
        handle: &mut EventStreamHandle,
    ) -> Option<EventStreamMessage> {
        if !self
            .stream_state
            .as_ref()
            .is_some_and(|state| state.token == handle.id)
        {
            return None;
        }
        let message = self.next_stream_frame_raw().await?;
        match &message {
            EventStreamMessage::Active { cursor, .. }
            | EventStreamMessage::Heartbeat { cursor } => {
                if cursor.is_some() {
                    handle.cursor = cursor.clone();
                }
            }
            EventStreamMessage::Event(EventItem {
                cursor: Some(cursor),
                ..
            }) => {
                handle.cursor = Some(cursor.clone());
            }
            _ => {}
        }
        if matches!(message, EventStreamMessage::Terminated) {
            self.close_event_stream_state();
        }
        Some(message)
    }

    /// Explicitly cancel an open push subscription. On stdio this sends
    /// `notifications/cancelled`; on HTTP it aborts the response stream.
    pub async fn close_event_stream(&mut self, _handle: EventStreamHandle) -> Result<(), McpError> {
        self.close_event_stream_state();
        match &mut self.session {
            Session::Stdio(transport) => transport
                .cancel_event_stream("client closed event stream")
                .await
                .map_err(McpError::from_transport),
            Session::Http(_) => Ok(()),
        }
    }

    fn close_event_stream_state(&mut self) {
        if let Some(state) = self.stream_state.take() {
            if let Some(stream) = state.http {
                stream.abort();
            }
        }
    }

    /// Pull one frame, waiting as needed. `None` means the stream is over and
    /// all buffered frames were delivered.
    async fn next_stream_frame_raw(&mut self) -> Option<EventStreamMessage> {
        let state = self.stream_state.as_ref()?;
        let (request_id, is_http) = (state.request_id.clone(), state.http.is_some());
        loop {
            if let Some(message) = self.pop_stream_pending() {
                return Some(message);
            }
            match self.stream_state.as_ref() {
                None => return None,
                Some(state) if state.terminated => return None,
                _ => {}
            }
            if is_http {
                let frame = {
                    let state = self.stream_state.as_mut()?;
                    state.http.as_mut()?.recv().await
                };
                match frame {
                    Some(HttpEventStreamFrame::Notification(notification)) => {
                        let request_id = request_id.clone();
                        if let Some(message) = notification_to_message(&notification, &request_id) {
                            self.push_stream_pending(message);
                        }
                    }
                    Some(HttpEventStreamFrame::Closed(_)) | None => {
                        let terminated = EventStreamMessage::Terminated;
                        if let Some(state) = self.stream_state.as_mut() {
                            state.terminated = true;
                        }
                        self.push_stream_pending(terminated);
                    }
                }
            } else {
                let notifications = match &mut self.session {
                    Session::Stdio(transport) => transport.drain_notifications().await,
                    Session::Http(_) => Vec::new(),
                };
                for notification in notifications {
                    let request_id = request_id.clone();
                    if let Some(message) = notification_to_message(&notification, &request_id) {
                        self.push_stream_pending(message);
                    }
                }
                let closed = match &mut self.session {
                    Session::Stdio(transport) => {
                        transport.poll_event_stream_closed().ok().flatten()
                    }
                    Session::Http(_) => None,
                };
                if closed.is_some() {
                    if let Some(state) = self.stream_state.as_mut() {
                        state.terminated = true;
                    }
                    self.push_stream_pending(EventStreamMessage::Terminated);
                } else if self.pop_stream_pending().is_none() {
                    tokio::time::sleep(STDIO_POLL_INTERVAL).await;
                }
            }
        }
    }

    fn push_stream_pending(&mut self, message: EventStreamMessage) {
        if let Some(state) = self.stream_state.as_mut() {
            state.pending.push_back(message);
        }
    }

    fn pop_stream_pending(&mut self) -> Option<EventStreamMessage> {
        self.stream_state.as_mut()?.pending.pop_front()
    }
}

/// Convert a `notifications/events/*` message to the public enum, when it
/// belongs to the given subscription. Returns `None` for unrelated messages.
fn notification_to_message(
    notification: &JsonRpcNotification,
    request_id: &RequestId,
) -> Option<EventStreamMessage> {
    let params = notification.params.as_ref()?;
    let sub = params
        .get("_meta")
        .and_then(|meta| meta.get("io.modelcontextprotocol/subscriptionId"))?;
    let matches = match request_id {
        RequestId::Number(number) => {
            sub.as_i64() == Some(*number) || sub.as_str() == Some(&number.to_string())
        }
        RequestId::String(string) => sub.as_str() == Some(string.as_str()),
    };
    if !matches {
        return None;
    }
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
        match notification_to_message(&notification, &RequestId::Number(3)).unwrap() {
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
}
