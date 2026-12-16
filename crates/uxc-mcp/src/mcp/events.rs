use super::events_contract::{
    parse_consumption_declaration, EventConsumptionDeclaration, EventConsumptionError,
};
use super::{McpClient, McpError, Session};
use crate::types::events_client_capabilities;
use serde::{Deserialize, Serialize};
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

    fn event_item(identity: Value) -> Value {
        let mut item = json!({
            "eventId": "reading-1",
            "name": "reading",
            "timestamp": "2026-12-16T00:00:00Z",
            "data": {"value": 4},
            "cursor": "next+/=",
            "_meta": {"groupKey": "reading"},
        });
        if let Value::Object(identity) = identity {
            item.as_object_mut().unwrap().extend(identity);
        }
        item
    }

    #[test]
    fn poll_preserves_entity_and_operation_keys() {
        let page = json!({
            "events": [event_item(json!({
                "entityKey": "example:comment:42",
                "operationKey": "example:comment:42:created",
            }))],
            "cursor": "next+/=",
        });
        let result: PollEventsResult = serde_json::from_value(page).unwrap();
        let item = &result.events[0];
        assert_eq!(item.entity_key.as_deref(), Some("example:comment:42"));
        assert_eq!(
            item.operation_key.as_deref(),
            Some("example:comment:42:created")
        );
        assert_eq!(item.event_id, "reading-1");
        assert_eq!(item.cursor.as_deref(), Some("next+/="));
        assert_eq!(item.data, json!({"value": 4}));

        let wire = serde_json::to_value(item).unwrap();
        assert_eq!(wire["entityKey"], "example:comment:42");
        assert_eq!(wire["operationKey"], "example:comment:42:created");
        assert_eq!(wire["eventId"], "reading-1");
        assert_eq!(wire["cursor"], "next+/=");
        assert_eq!(wire["data"], json!({"value": 4}));
    }

    #[test]
    fn poll_keeps_missing_or_partial_identity_keys_absent() {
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
            let page = json!({"events": [event_item(identity)]});
            let result: PollEventsResult = serde_json::from_value(page).unwrap();
            let item = &result.events[0];
            assert_eq!(item.entity_key.as_deref(), entity);
            assert_eq!(item.operation_key.as_deref(), operation);
            assert_eq!(item.event_id, "reading-1");

            let wire = serde_json::to_value(item).unwrap();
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
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct EventDescriptor {
    /// Name accepted by `events/poll` or `events/resolve`.
    pub name: String,
    /// Optional display title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Optional untrusted description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// JSON Schema for arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
    /// JSON Schema for event data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_schema: Option<Value>,
    /// Advertised delivery modes, such as `poll` or `webhook`.
    #[serde(default)]
    pub delivery: Vec<String>,
    /// Optional server extension metadata (`_meta`), preserved verbatim.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

impl EventDescriptor {
    /// Parse `_meta["io.holon.consumption"]` according to contract v1.
    ///
    /// Returns `Ok(None)` when `_meta` is absent or contains only unrelated
    /// extension keys; unknown extensions are never misrecognized as exclusive
    /// declarations.
    pub fn consumption_declaration(
        &self,
    ) -> Result<Option<EventConsumptionDeclaration>, EventConsumptionError> {
        parse_consumption_declaration(self.meta.as_ref())
    }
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
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct EventItem {
    /// Server-provided event ID.
    pub event_id: String,
    /// Event descriptor name.
    pub name: String,
    /// Optional server-provided timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    /// Dynamic event payload.
    pub data: Value,
    /// Opaque cursor associated with this item, if supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,

    /// Optional server-provided business entity key, preserved verbatim.
    ///
    /// Hosts can use it to correlate multiple deliveries that concern the
    /// same entity, for example one comment. It is transport metadata only:
    /// the client never derives it from `data`, and it does not deduplicate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_key: Option<String>,

    /// Optional server-provided operation key for this occurrence, preserved
    /// verbatim. It names the operation that produced the event; the client
    /// does not infer it when the server omits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_key: Option<String>,

    /// Optional server extension metadata (`_meta`), for example index or
    /// wake-gating hints. Untrusted; kept separate from the business `data`.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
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

    pub(super) async fn events_request(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, McpError> {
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
