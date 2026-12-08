use super::{McpClient, McpError, Session};
use crate::types::events_client_capabilities;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio::time::timeout;

/// Request a single page of the event catalog.
#[derive(Debug, Clone, Default)]
pub struct ListEventsParams {
    /// Opaque `next_cursor` from a previous page; `None` starts at the beginning.
    pub cursor: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_cursor_preserves_absence_and_strings() {
        for events in [
            json!([]),
            json!([{"eventId": "1", "name": "reading", "data": null}]),
        ] {
            for (cursor, expected) in [
                (None, None),
                (Some(Value::Null), None),
                (Some(json!("")), Some("")),
                (Some(json!("opaque+/=")), Some("opaque+/=")),
            ] {
                let mut page = json!({"events": events});
                if let Some(cursor) = cursor {
                    page["cursor"] = cursor;
                }
                let result: PollEventsResult = serde_json::from_value(page).unwrap();
                assert_eq!(result.cursor.as_deref(), expected);
                assert_eq!(result.events.len(), events.as_array().unwrap().len());
            }
        }
    }

    #[test]
    fn malformed_poll_cursor_reports_only_the_json_type() {
        for (cursor, actual) in [
            (json!({"secret": "fixture-marker"}), "object"),
            (json!(["fixture-marker"]), "array"),
            (json!(123456), "number"),
            (json!(true), "boolean"),
        ] {
            let err =
                serde_json::from_value::<PollEventsResult>(json!({"events": [], "cursor": cursor}))
                    .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("events/poll.cursor: expected string or null, got {actual}")
            );
        }
    }
}

/// Request a single poll. The caller owns cursor storage and scheduling.
#[derive(Clone)]
pub struct PollEventsParams {
    /// Name of the event descriptor to poll.
    pub name: String,
    /// Optional server-defined arguments.
    pub arguments: Map<String, Value>,
    /// Opaque checkpoint; `None` sends a null cursor to establish a starting point.
    pub cursor: Option<String>,
    /// Optional maximum age in milliseconds.
    pub max_age_ms: Option<u64>,
    /// Optional maximum number of events.
    pub max_events: Option<u64>,
}

impl PollEventsParams {
    /// Start with no cursor, arguments, or limits.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            arguments: Map::new(),
            cursor: None,
            max_age_ms: None,
            max_events: None,
        }
    }
}

/// One event advertised by the server.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct EventDescriptor {
    /// Name accepted by `events/poll`.
    pub name: String,
    /// Optional display title.
    pub title: Option<String>,
    /// Optional untrusted description.
    pub description: Option<String>,
    /// JSON Schema for arguments.
    pub input_schema: Option<Value>,
    /// JSON Schema for event data.
    pub payload_schema: Option<Value>,
    /// Advertised delivery modes, such as `poll` or `webhook`.
    #[serde(default)]
    pub delivery: Vec<String>,
}

/// One event catalog page, never automatically advanced.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct ListEventsResult {
    /// Event descriptors in this page.
    pub events: Vec<EventDescriptor>,
    /// Opaque next page cursor, if there is another page.
    pub next_cursor: Option<String>,
}

/// One received event. Treat all server-supplied fields as untrusted.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct EventItem {
    /// Server-provided event ID.
    pub event_id: String,
    /// Event descriptor name.
    pub name: String,
    /// Optional server-provided timestamp.
    pub timestamp: Option<String>,
    /// Dynamic event payload.
    pub data: Value,
    /// Opaque cursor associated with this item, if supplied.
    pub cursor: Option<String>,

    /// Optional server extension metadata (`_meta`), for example index or
    /// wake-gating hints. Untrusted; kept separate from the business `data`.
    #[serde(rename = "_meta", default)]
    pub _meta: Option<Value>,
}

/// Result of one poll; none of these hints triggers additional polling.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "PollEventsWire")]
#[non_exhaustive]
pub struct PollEventsResult {
    /// Events returned by this poll.
    pub events: Vec<EventItem>,
    /// Opaque checkpoint to consider persisting after durable processing.
    /// A missing or null checkpoint is `None`; an empty string is preserved.
    pub cursor: Option<String>,
    /// Server reports a gap or omitted history.
    pub truncated: bool,
    /// Server reports more available events.
    pub has_more: bool,
    /// Suggested delay in milliseconds.
    pub next_poll_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PollEventsWire {
    events: Vec<EventItem>,
    #[serde(default)]
    cursor: Value,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    has_more: bool,
    next_poll_ms: Option<u64>,
}

impl TryFrom<PollEventsWire> for PollEventsResult {
    type Error = McpError;

    fn try_from(wire: PollEventsWire) -> Result<Self, McpError> {
        let wrong_type = |actual| Err(McpError::PollCursorType { actual });
        let cursor = match wire.cursor {
            Value::Null => None,
            Value::String(cursor) => Some(cursor),
            Value::Bool(_) => return wrong_type("boolean"),
            Value::Number(_) => return wrong_type("number"),
            Value::Array(_) => return wrong_type("array"),
            Value::Object(_) => return wrong_type("object"),
        };
        Ok(Self {
            events: wire.events,
            cursor,
            truncated: wire.truncated,
            has_more: wire.has_more,
            next_poll_ms: wire.next_poll_ms,
        })
    }
}

impl McpClient {
    /// Fetch one event catalog page, if Events was negotiated.
    pub async fn list_events_page(
        &mut self,
        params: ListEventsParams,
    ) -> Result<ListEventsResult, McpError> {
        let mut args = Map::new();
        if let Some(cursor) = params.cursor {
            args.insert("cursor".to_owned(), Value::String(cursor));
        }
        serde_json::from_value(self.events_request("events/list", args.into()).await?)
            .map_err(|_| McpError::protocol())
    }

    /// Send one poll, if Events was negotiated. Modern HTTP may first read
    /// descriptors to compute routing headers; it never resends the poll.
    pub async fn poll_events_once(
        &mut self,
        params: PollEventsParams,
    ) -> Result<PollEventsResult, McpError> {
        let mut args = Map::from_iter([
            ("name".to_owned(), Value::String(params.name)),
            ("cursor".to_owned(), json!(params.cursor)),
        ]);
        if !params.arguments.is_empty() {
            args.insert("arguments".to_owned(), Value::Object(params.arguments));
        }
        if let Some(age) = params.max_age_ms {
            args.insert("maxAgeMs".to_owned(), Value::from(age));
        }
        if let Some(limit) = params.max_events {
            args.insert("maxEvents".to_owned(), Value::from(limit));
        }
        // Keep cursor type errors separate from other malformed results and
        // from actual JSON-RPC errors; never retain raw serde diagnostics.
        let wire: PollEventsWire =
            serde_json::from_value(self.events_request("events/poll", args.into()).await?)
                .map_err(|_| McpError::protocol())?;
        wire.try_into()
    }

    async fn events_request(&mut self, method: &str, params: Value) -> Result<Value, McpError> {
        if !self.discovery.capabilities.events {
            return Err(McpError::UnsupportedCapability);
        }
        if method == "events/poll" && params["name"].as_str() == Some("") {
            return Err(McpError::Configuration);
        }
        let capabilities = events_client_capabilities();
        let budget = self.start_request()?;
        let response = timeout(budget, async {
            match &mut self.session {
                Session::Stdio(transport) => {
                    transport
                        .call_events(method, params, &capabilities, budget)
                        .await
                }
                Session::Http(transport) => {
                    transport.call_events(method, params, &capabilities).await
                }
            }
        })
        .await;
        self.finish_request(response)
    }
}
