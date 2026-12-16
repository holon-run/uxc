//! Transport types and RPC methods for exclusive single-consumer MCP event
//! sources (contract v1: descriptor consumption metadata, `events/resolve`,
//! and `events/collect`).
//!
//! UXC acts strictly as a protocol transport: it preserves declarations,
//! verified upstream identity strings, stream intake arguments, routing
//! predicates, routing keys, event IDs, cursors, structured gaps, and redacted
//! errors without interpreting platform fields, deciding routing targets, or
//! owning leases or business checkpoints.

use super::{McpClient, McpError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// MCP `EventDescriptor._meta` extension key for consumption declarations.
pub const CONSUMPTION_META_KEY: &str = "io.holon.consumption";

const CONTRACT_VERSION: u32 = 1;
const MAX_BRANCHES: usize = 16;
const MAX_TERMS_PER_BRANCH: usize = 16;
const MAX_TOTAL_TERMS: usize = 64;
const MAX_VALUES_PER_TERM: usize = 128;
const MAX_VALUE_BYTES: usize = 256;
const MAX_ROUTING_KEYS: usize = 32;
const MAX_SOURCE_EVENT_ID_BYTES: usize = 256;
const MAX_EVENT_TYPE_BYTES: usize = 128;

/// Consumption mode declared in `EventDescriptor._meta["io.holon.consumption"]`
/// or returned by `events/resolve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EventConsumptionMode {
    /// Single-consumer stream using `events/resolve` and `events/collect`.
    ExclusiveSingleConsumer,
    /// Ordinary replayable source using `events/poll` or `events/stream`.
    Replayable,
}

/// Recovery semantics declared alongside [`EventConsumptionMode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EventRecoveryMode {
    /// Upstream retains an unconfirmed offset queue confirmed on subsequent collect.
    Offset,
    /// Upstream delivers live push occurrences without historical replay.
    LiveOnly,
    /// Ordinary replayable cursor semantics.
    CursorReplay,
}

/// Validated v1 consumption declaration parsed from
/// `EventDescriptor._meta["io.holon.consumption"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct EventConsumptionDeclaration {
    /// Contract schema version (`1`).
    pub schema_version: u32,
    /// Declared consumption mode.
    pub mode: EventConsumptionMode,
    /// Declared recovery mode (`Some(Offset | LiveOnly)` for exclusive sources).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<EventRecoveryMode>,
}

/// Validation failure when parsing `EventDescriptor._meta["io.holon.consumption"]`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum EventConsumptionError {
    /// The declaration specified an integer `schemaVersion` other than `1`.
    #[error("unsupported event consumption contract schemaVersion: {version}")]
    UnsupportedVersion { version: i64 },
    /// `_meta` or `_meta["io.holon.consumption"]` violated contract v1 shape rules.
    #[error("invalid event consumption declaration")]
    InvalidDeclaration,
}

/// Parse `EventDescriptor._meta["io.holon.consumption"]` under contract v1.
///
/// Unrelated extension keys under `_meta` are ignored and return `Ok(None)`.
pub(super) fn parse_consumption_declaration(
    meta: Option<&Value>,
) -> Result<Option<EventConsumptionDeclaration>, EventConsumptionError> {
    let Some(meta) = meta else {
        return Ok(None);
    };
    let Some(meta_obj) = meta.as_object() else {
        return Err(EventConsumptionError::InvalidDeclaration);
    };
    let Some(decl) = meta_obj.get(CONSUMPTION_META_KEY) else {
        return Ok(None);
    };
    if decl.is_null() {
        return Ok(None);
    }
    let Some(obj) = decl.as_object() else {
        return Err(EventConsumptionError::InvalidDeclaration);
    };
    for key in obj.keys() {
        if !matches!(key.as_str(), "schemaVersion" | "mode" | "recovery") {
            return Err(EventConsumptionError::InvalidDeclaration);
        }
    }
    let version = match obj.get("schemaVersion") {
        Some(Value::Number(n)) => n
            .as_i64()
            .ok_or(EventConsumptionError::InvalidDeclaration)?,
        _ => return Err(EventConsumptionError::InvalidDeclaration),
    };
    if version != i64::from(CONTRACT_VERSION) {
        return Err(EventConsumptionError::UnsupportedVersion { version });
    }
    let mode = match obj.get("mode").and_then(Value::as_str) {
        Some("exclusive_single_consumer") => EventConsumptionMode::ExclusiveSingleConsumer,
        Some("replayable") => EventConsumptionMode::Replayable,
        _ => return Err(EventConsumptionError::InvalidDeclaration),
    };
    let recovery = match obj.get("recovery") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => match raw.as_str() {
            "offset" => Some(EventRecoveryMode::Offset),
            "live_only" => Some(EventRecoveryMode::LiveOnly),
            "cursor_replay" => Some(EventRecoveryMode::CursorReplay),
            _ => return Err(EventConsumptionError::InvalidDeclaration),
        },
        Some(_) => return Err(EventConsumptionError::InvalidDeclaration),
    };
    match (mode, recovery) {
        (
            EventConsumptionMode::ExclusiveSingleConsumer,
            Some(EventRecoveryMode::Offset | EventRecoveryMode::LiveOnly),
        ) => Ok(Some(EventConsumptionDeclaration {
            schema_version: CONTRACT_VERSION,
            mode,
            recovery,
        })),
        (EventConsumptionMode::Replayable, None | Some(EventRecoveryMode::CursorReplay)) => {
            Ok(Some(EventConsumptionDeclaration {
                schema_version: CONTRACT_VERSION,
                mode,
                recovery,
            }))
        }
        _ => Err(EventConsumptionError::InvalidDeclaration),
    }
}

/// Parameters for one side-effect-free `events/resolve` RPC.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveEventParams {
    /// Contract schema version (`1` for contract v1).
    pub schema_version: u32,
    /// Event descriptor name to resolve.
    pub name: String,
    /// Subscription arguments validated against the descriptor's `inputSchema`.
    pub arguments: Map<String, Value>,
    /// Optional non-secret installation-level parameters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installation_scope: Option<Map<String, Value>>,
}

impl ResolveEventParams {
    /// Start a contract v1 resolve request with empty arguments and no installation scope.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            schema_version: CONTRACT_VERSION,
            name: name.into(),
            arguments: Map::new(),
            installation_scope: None,
        }
    }
}

/// Consumption metadata returned by `events/resolve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ResolvedEventConsumptionWire", rename_all = "camelCase")]
#[non_exhaustive]
pub struct ResolvedEventConsumption {
    /// Declared consumption mode (`ExclusiveSingleConsumer`).
    pub mode: EventConsumptionMode,
    /// Declared recovery mode (`Offset` or `LiveOnly`).
    pub recovery: EventRecoveryMode,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResolvedEventConsumptionWire {
    mode: EventConsumptionMode,
    recovery: EventRecoveryMode,
}

impl TryFrom<ResolvedEventConsumptionWire> for ResolvedEventConsumption {
    type Error = McpError;

    fn try_from(wire: ResolvedEventConsumptionWire) -> Result<Self, Self::Error> {
        match (wire.mode, wire.recovery) {
            (
                EventConsumptionMode::ExclusiveSingleConsumer,
                EventRecoveryMode::Offset | EventRecoveryMode::LiveOnly,
            ) => Ok(Self {
                mode: wire.mode,
                recovery: wire.recovery,
            }),
            _ => Err(McpError::protocol()),
        }
    }
}

/// Verified upstream identity returned by `events/resolve`.
///
/// Transport metadata only: UXC preserves these strings verbatim without
/// interpreting platform semantics or deriving host leases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[non_exhaustive]
pub struct VerifiedUpstreamIdentity {
    /// Verified upstream environment or API host.
    pub environment: String,
    /// Verified upstream principal kind.
    pub principal_kind: String,
    /// Verified upstream principal identifier.
    pub principal_id: String,
}

/// Stream descriptor returned by `events/resolve`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "ResolvedEventStreamWire", rename_all = "camelCase")]
#[non_exhaustive]
pub struct ResolvedEventStream {
    /// Stream identifier within the verified upstream source.
    pub stream_id: String,
    /// Canonical installation-wide intake scope digest.
    pub intake_scope_digest: String,
    /// Installation-wide intake arguments echoed back to `events/collect`.
    pub intake_arguments: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResolvedEventStreamWire {
    stream_id: String,
    intake_scope_digest: String,
    #[serde(default)]
    intake_arguments: Option<Map<String, Value>>,
}

impl TryFrom<ResolvedEventStreamWire> for ResolvedEventStream {
    type Error = McpError;

    fn try_from(wire: ResolvedEventStreamWire) -> Result<Self, Self::Error> {
        Ok(Self {
            stream_id: wire.stream_id,
            intake_scope_digest: wire.intake_scope_digest,
            intake_arguments: wire.intake_arguments.unwrap_or_default(),
        })
    }
}

/// Routing predicate mode compiled by `events/resolve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RoutePredicateMode {
    /// Disjunctive normal form (`anyOf` branches of `allOf` atomic terms).
    Filtered,
    /// Explicit match-all predicate (`anyOf` must be omitted on wire).
    MatchAll,
}

/// Closed atomic operator set for [`RoutePredicateTerm`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RoutePredicateOp {
    /// Exact membership of a single value (`values.len() == 1`).
    Eq,
    /// Non-empty intersection with `values`.
    In,
    /// Non-empty key values with empty intersection against `values`.
    NotIn,
}

/// One atomic comparison inside a [`RoutePredicateBranch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RoutePredicateTermWire", rename_all = "camelCase")]
#[non_exhaustive]
pub struct RoutePredicateTerm {
    /// Normalized routing key name (`^[a-z][a-z0-9_.-]{0,63}$`).
    pub key: String,
    /// Closed comparison operator.
    pub op: RoutePredicateOp,
    /// Non-empty bounded comparison values (exact UTF-8 byte matching).
    pub values: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RoutePredicateTermWire {
    key: String,
    op: RoutePredicateOp,
    values: Vec<String>,
}

impl TryFrom<RoutePredicateTermWire> for RoutePredicateTerm {
    type Error = McpError;

    fn try_from(wire: RoutePredicateTermWire) -> Result<Self, Self::Error> {
        if !is_valid_routing_key(&wire.key) {
            return Err(McpError::protocol());
        }
        if wire.values.is_empty() || wire.values.len() > MAX_VALUES_PER_TERM {
            return Err(McpError::protocol());
        }
        if wire.op == RoutePredicateOp::Eq && wire.values.len() != 1 {
            return Err(McpError::protocol());
        }
        if wire
            .values
            .iter()
            .any(|v| v.is_empty() || v.len() > MAX_VALUE_BYTES)
        {
            return Err(McpError::protocol());
        }
        Ok(Self {
            key: wire.key,
            op: wire.op,
            values: wire.values,
        })
    }
}

/// One conjunction branch (`allOf`) inside a [`RoutePredicate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RoutePredicateBranchWire", rename_all = "camelCase")]
#[non_exhaustive]
pub struct RoutePredicateBranch {
    /// Non-empty conjunction of atomic terms (`1..=16`).
    pub all_of: Vec<RoutePredicateTerm>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RoutePredicateBranchWire {
    all_of: Vec<RoutePredicateTerm>,
}

impl TryFrom<RoutePredicateBranchWire> for RoutePredicateBranch {
    type Error = McpError;

    fn try_from(wire: RoutePredicateBranchWire) -> Result<Self, Self::Error> {
        if wire.all_of.is_empty() || wire.all_of.len() > MAX_TERMS_PER_BRANCH {
            return Err(McpError::protocol());
        }
        Ok(Self {
            all_of: wire.all_of,
        })
    }
}

/// Bounded DNF routing predicate returned by `events/resolve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Value", rename_all = "camelCase")]
#[non_exhaustive]
pub struct RoutePredicate {
    /// Contract schema version (`1`).
    pub schema_version: u32,
    /// `Filtered` or explicit `MatchAll`.
    pub mode: RoutePredicateMode,
    /// Disjunction branches when `mode == Filtered`; `None` when `mode == MatchAll`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub any_of: Option<Vec<RoutePredicateBranch>>,
}

impl TryFrom<Value> for RoutePredicate {
    type Error = McpError;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        let Some(obj) = value.as_object() else {
            return Err(McpError::protocol());
        };
        for key in obj.keys() {
            if !matches!(key.as_str(), "schemaVersion" | "mode" | "anyOf") {
                return Err(McpError::protocol());
            }
        }
        if !is_contract_version_one(obj.get("schemaVersion")) {
            return Err(McpError::protocol());
        }
        let mode: RoutePredicateMode = obj
            .get("mode")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .ok_or_else(McpError::protocol)?;
        match mode {
            RoutePredicateMode::MatchAll => {
                // Supplying `anyOf` (including `anyOf: null`) with `match_all` is invalid.
                if obj.contains_key("anyOf") {
                    return Err(McpError::protocol());
                }
                Ok(Self {
                    schema_version: CONTRACT_VERSION,
                    mode,
                    any_of: None,
                })
            }
            RoutePredicateMode::Filtered => {
                let Some(raw_any_of) = obj.get("anyOf") else {
                    return Err(McpError::protocol());
                };
                let branches: Vec<RoutePredicateBranch> =
                    serde_json::from_value(raw_any_of.clone()).map_err(|_| McpError::protocol())?;
                if branches.is_empty() || branches.len() > MAX_BRANCHES {
                    return Err(McpError::protocol());
                }
                let total_terms: usize = branches.iter().map(|b| b.all_of.len()).sum();
                if total_terms > MAX_TOTAL_TERMS {
                    return Err(McpError::protocol());
                }
                Ok(Self {
                    schema_version: CONTRACT_VERSION,
                    mode,
                    any_of: Some(branches),
                })
            }
        }
    }
}

/// Result of one side-effect-free `events/resolve` RPC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "ResolveEventWire", rename_all = "camelCase")]
#[non_exhaustive]
pub struct ResolveEventResult {
    /// Contract schema version (`1`).
    pub schema_version: u32,
    /// Resolved consumption declaration.
    pub consumption: ResolvedEventConsumption,
    /// Verified upstream source identity.
    pub verified_upstream: VerifiedUpstreamIdentity,
    /// Resolved single-consumer stream metadata.
    pub stream: ResolvedEventStream,
    /// Compiled bounded routing predicate.
    pub route: RoutePredicate,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResolveEventWire {
    schema_version: Value,
    consumption: ResolvedEventConsumption,
    verified_upstream: VerifiedUpstreamIdentity,
    stream: ResolvedEventStream,
    route: RoutePredicate,
}

impl TryFrom<ResolveEventWire> for ResolveEventResult {
    type Error = McpError;

    fn try_from(wire: ResolveEventWire) -> Result<Self, Self::Error> {
        if !is_contract_version_one(Some(&wire.schema_version)) {
            return Err(McpError::protocol());
        }
        Ok(Self {
            schema_version: CONTRACT_VERSION,
            consumption: wire.consumption,
            verified_upstream: wire.verified_upstream,
            stream: wire.stream,
            route: wire.route,
        })
    }
}

/// Parameters for one exclusive stream `events/collect` RPC.
#[derive(Debug, Clone, PartialEq)]
pub struct CollectEventsParams {
    /// Contract schema version (`1` for contract v1).
    pub schema_version: u32,
    /// Stream identifier returned by `events/resolve`.
    pub stream_id: String,
    /// Installation-wide intake arguments returned by `events/resolve`.
    pub intake_arguments: Map<String, Value>,
    /// Last durably committed stream cursor; `None` sends JSON `null`.
    pub cursor: Option<String>,
    /// Optional maximum number of events to return.
    pub max_events: Option<u64>,
    /// Optional maximum event age in milliseconds.
    pub max_age_ms: Option<u64>,
}

impl CollectEventsParams {
    /// Start a contract v1 collect request with empty intake arguments and a null cursor.
    pub fn new(stream_id: impl Into<String>) -> Self {
        Self {
            schema_version: CONTRACT_VERSION,
            stream_id: stream_id.into(),
            intake_arguments: Map::new(),
            cursor: None,
            max_events: None,
            max_age_ms: None,
        }
    }
}

/// Advisory wake classification carried on a [`CollectedEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EventWakeClass {
    Immediate,
    Windowed,
    RecordOnly,
}

/// Advisory lifecycle hint carried inside [`EventInboxHints`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[non_exhaustive]
pub struct EventInboxLifecycle {
    /// Whether this occurrence terminates an ephemeral subscription.
    pub terminal: bool,
}

/// Advisory inbox projection hints carried on a [`CollectedEvent`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(try_from = "EventInboxHintsWire", rename_all = "camelCase")]
#[non_exhaustive]
pub struct EventInboxHints {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_class: Option<EventWakeClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<EventInboxLifecycle>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EventInboxHintsWire {
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    group_key: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    wake_class: Option<EventWakeClass>,
    #[serde(default)]
    lifecycle: Option<EventInboxLifecycle>,
}

impl TryFrom<EventInboxHintsWire> for EventInboxHints {
    type Error = McpError;

    fn try_from(wire: EventInboxHintsWire) -> Result<Self, Self::Error> {
        for field in [&wire.subject, &wire.group_key, &wire.summary] {
            if field.as_deref().is_some_and(str::is_empty) {
                return Err(McpError::protocol());
            }
        }
        Ok(Self {
            subject: wire.subject,
            group_key: wire.group_key,
            summary: wire.summary,
            wake_class: wire.wake_class,
            lifecycle: wire.lifecycle,
        })
    }
}

/// Closed gap category reported by `events/collect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EventGapKind {
    UpstreamRetentionExceeded,
    LiveDisconnect,
    BufferOverflow,
    ProcessRestart,
    CursorExpired,
    HostBackpressureOverflow,
}

/// Structured stream discontinuity reported by `events/collect`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "EventStreamGapWire", rename_all = "camelCase")]
#[non_exhaustive]
pub struct EventStreamGap {
    /// Closed gap category.
    pub kind: EventGapKind,
    /// All contract v1 gap kinds are non-replayable (`false`).
    pub replayable: bool,
    /// Non-empty machine-readable discontinuity reason.
    pub reason: String,
    /// Cursor prior to the gap, if known.
    #[serde(default)]
    pub since_cursor: Option<String>,
    /// RFC 3339 UTC timestamp when the gap was observed.
    pub observed_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EventStreamGapWire {
    kind: EventGapKind,
    replayable: bool,
    reason: String,
    #[serde(default)]
    since_cursor: Option<String>,
    observed_at: String,
}

impl TryFrom<EventStreamGapWire> for EventStreamGap {
    type Error = McpError;

    fn try_from(wire: EventStreamGapWire) -> Result<Self, Self::Error> {
        if wire.replayable || wire.reason.is_empty() || !is_valid_rfc3339_utc(&wire.observed_at) {
            return Err(McpError::protocol());
        }
        Ok(Self {
            kind: wire.kind,
            replayable: wire.replayable,
            reason: wire.reason,
            since_cursor: wire.since_cursor,
            observed_at: wire.observed_at,
        })
    }
}

/// One collected event envelope returned by `events/collect`.
///
/// Treat all server-supplied fields as untrusted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "CollectedEventWire", rename_all = "camelCase")]
#[non_exhaustive]
pub struct CollectedEvent {
    /// Stable provider-scoped event identity for source-level deduplication.
    pub source_event_id: String,
    /// Canonical upstream event type.
    pub event_type: String,
    /// Descriptors on this plugin that the event is eligible to satisfy.
    pub eligible_descriptors: Vec<String>,
    /// RFC 3339 UTC timestamp.
    pub timestamp: String,
    /// Opaque normalized multi-value routing keys (`key -> values`).
    pub routing_keys: BTreeMap<String, Vec<String>>,
    /// Dynamic untrusted event payload.
    pub payload: Value,
    /// Optional server-provided business entity key, preserved verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_key: Option<String>,
    /// Optional server-provided operation key, preserved verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_key: Option<String>,
    /// Optional advisory inbox hints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_hints: Option<EventInboxHints>,
    /// Optional per-descriptor advisory inbox hints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub descriptor_hints: Option<BTreeMap<String, EventInboxHints>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CollectedEventWire {
    source_event_id: String,
    event_type: String,
    eligible_descriptors: Vec<String>,
    timestamp: String,
    routing_keys: BTreeMap<String, Vec<String>>,
    payload: Value,
    #[serde(default)]
    entity_key: Option<String>,
    #[serde(default)]
    operation_key: Option<String>,
    #[serde(default)]
    inbox_hints: Option<EventInboxHints>,
    #[serde(default)]
    descriptor_hints: Option<BTreeMap<String, EventInboxHints>>,
}

impl TryFrom<CollectedEventWire> for CollectedEvent {
    type Error = McpError;

    fn try_from(wire: CollectedEventWire) -> Result<Self, Self::Error> {
        if wire.source_event_id.is_empty() || wire.source_event_id.len() > MAX_SOURCE_EVENT_ID_BYTES
        {
            return Err(McpError::protocol());
        }
        if wire.event_type.is_empty() || wire.event_type.len() > MAX_EVENT_TYPE_BYTES {
            return Err(McpError::protocol());
        }
        if wire.eligible_descriptors.is_empty()
            || wire.eligible_descriptors.iter().any(String::is_empty)
        {
            return Err(McpError::protocol());
        }
        if !is_valid_rfc3339_utc(&wire.timestamp) {
            return Err(McpError::protocol());
        }
        if wire.routing_keys.len() > MAX_ROUTING_KEYS {
            return Err(McpError::protocol());
        }
        for (key, values) in &wire.routing_keys {
            if !is_valid_routing_key(key) || values.len() > MAX_VALUES_PER_TERM {
                return Err(McpError::protocol());
            }
            if values
                .iter()
                .any(|v| v.is_empty() || v.len() > MAX_VALUE_BYTES)
            {
                return Err(McpError::protocol());
            }
        }
        if let Some(desc_hints) = &wire.descriptor_hints {
            if desc_hints.keys().any(String::is_empty) {
                return Err(McpError::protocol());
            }
        }
        Ok(Self {
            source_event_id: wire.source_event_id,
            event_type: wire.event_type,
            eligible_descriptors: wire.eligible_descriptors,
            timestamp: wire.timestamp,
            routing_keys: wire.routing_keys,
            payload: wire.payload,
            entity_key: wire.entity_key,
            operation_key: wire.operation_key,
            inbox_hints: wire.inbox_hints,
            descriptor_hints: wire.descriptor_hints,
        })
    }
}

/// Result of one `events/collect` batch.
///
/// The host owns cursor persistence, deduplication, routing, and scheduling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "CollectEventsWire", rename_all = "camelCase")]
#[non_exhaustive]
pub struct CollectEventsResult {
    /// Contract schema version (`1`).
    pub schema_version: u32,
    /// Stream identifier for this batch.
    pub stream_id: String,
    /// Collected event envelopes in server order.
    pub events: Vec<CollectedEvent>,
    /// Opaque stream cursor: omitted or `null` is `None` (clear), `""` is
    /// `Some("")` (explicitly unchanged), non-empty string replaces the cursor.
    pub cursor: Option<String>,
    /// Server reports more available events.
    pub has_more: bool,
    /// Suggested delay in milliseconds before the next collect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_poll_ms: Option<u64>,
    /// Structured stream discontinuity, or `None` when continuous.
    #[serde(default)]
    pub gap: Option<EventStreamGap>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CollectEventsWire {
    schema_version: Value,
    stream_id: String,
    events: Vec<CollectedEvent>,
    #[serde(default)]
    cursor: Value,
    #[serde(default)]
    has_more: bool,
    next_poll_ms: Option<u64>,
    #[serde(default)]
    gap: Option<EventStreamGap>,
}

impl TryFrom<CollectEventsWire> for CollectEventsResult {
    type Error = McpError;

    fn try_from(wire: CollectEventsWire) -> Result<Self, Self::Error> {
        if !is_contract_version_one(Some(&wire.schema_version)) || wire.stream_id.is_empty() {
            return Err(McpError::protocol());
        }
        let wrong_type = |actual| Err(McpError::CollectCursorType { actual });
        let cursor = match wire.cursor {
            Value::Null => None,
            Value::String(cursor) => Some(cursor),
            Value::Bool(_) => return wrong_type("boolean"),
            Value::Number(_) => return wrong_type("number"),
            Value::Array(_) => return wrong_type("array"),
            Value::Object(_) => return wrong_type("object"),
        };
        Ok(Self {
            schema_version: CONTRACT_VERSION,
            stream_id: wire.stream_id,
            events: wire.events,
            cursor,
            has_more: wire.has_more,
            next_poll_ms: wire.next_poll_ms,
            gap: wire.gap,
        })
    }
}

impl McpClient {
    /// Send one side-effect-free `events/resolve` request, if Events was negotiated.
    pub async fn resolve_event(
        &mut self,
        params: ResolveEventParams,
    ) -> Result<ResolveEventResult, McpError> {
        if !self.discovery.capabilities.events {
            return Err(McpError::UnsupportedCapability);
        }
        if params.schema_version != CONTRACT_VERSION || params.name.is_empty() {
            return Err(McpError::Configuration);
        }
        let mut args = Map::from_iter([
            (
                "schemaVersion".to_owned(),
                Value::from(params.schema_version),
            ),
            ("name".to_owned(), Value::String(params.name)),
            ("arguments".to_owned(), Value::Object(params.arguments)),
        ]);
        if let Some(scope) = params.installation_scope {
            args.insert("installationScope".to_owned(), Value::Object(scope));
        }
        let wire: ResolveEventWire =
            serde_json::from_value(self.events_request("events/resolve", args.into()).await?)
                .map_err(|_| McpError::protocol())?;
        wire.try_into()
    }

    /// Send one `events/collect` batch request, if Events was negotiated.
    pub async fn collect_events_once(
        &mut self,
        params: CollectEventsParams,
    ) -> Result<CollectEventsResult, McpError> {
        if !self.discovery.capabilities.events {
            return Err(McpError::UnsupportedCapability);
        }
        if params.schema_version != CONTRACT_VERSION || params.stream_id.is_empty() {
            return Err(McpError::Configuration);
        }
        let mut args = Map::from_iter([
            (
                "schemaVersion".to_owned(),
                Value::from(params.schema_version),
            ),
            ("streamId".to_owned(), Value::String(params.stream_id)),
            (
                "intakeArguments".to_owned(),
                Value::Object(params.intake_arguments),
            ),
            ("cursor".to_owned(), json!(params.cursor)),
        ]);
        if let Some(limit) = params.max_events {
            args.insert("maxEvents".to_owned(), Value::from(limit));
        }
        if let Some(age) = params.max_age_ms {
            args.insert("maxAgeMs".to_owned(), Value::from(age));
        }
        let wire: CollectEventsWire =
            serde_json::from_value(self.events_request("events/collect", args.into()).await?)
                .map_err(|_| McpError::protocol())?;
        wire.try_into()
    }
}

fn is_contract_version_one(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Number(n)) if n.as_u64() == Some(u64::from(CONTRACT_VERSION)))
}

fn is_valid_routing_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    bytes[0].is_ascii_lowercase()
        && bytes[1..].iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        })
}

fn is_valid_rfc3339_utc(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 20 || bytes[bytes.len() - 1] != b'Z' {
        return false;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return false;
    }
    let parse_digits = |slice: &[u8]| -> Option<u32> {
        let mut acc = 0u32;
        for &b in slice {
            if !b.is_ascii_digit() {
                return None;
            }
            acc = acc * 10 + u32::from(b - b'0');
        }
        Some(acc)
    };
    let Some(year) = parse_digits(&bytes[0..4]) else {
        return false;
    };
    let Some(month) = parse_digits(&bytes[5..7]) else {
        return false;
    };
    let Some(day) = parse_digits(&bytes[8..10]) else {
        return false;
    };
    let Some(hour) = parse_digits(&bytes[11..13]) else {
        return false;
    };
    let Some(minute) = parse_digits(&bytes[14..16]) else {
        return false;
    };
    let Some(second) = parse_digits(&bytes[17..19]) else {
        return false;
    };
    let frac = &bytes[19..bytes.len() - 1];
    if !frac.is_empty() {
        if frac[0] != b'.' || frac.len() < 2 || frac.len() > 10 {
            return false;
        }
        if !frac[1..].iter().all(u8::is_ascii_digit) {
            return false;
        }
    }
    if !(1..=12).contains(&month) || hour > 23 || minute > 59 || second > 59 {
        return false;
    }
    let is_leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=max_day).contains(&day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::events::EventDescriptor;

    #[test]
    fn descriptor_consumption_parses_v1_and_ignores_unknown_meta() {
        let tg: EventDescriptor = serde_json::from_value(json!({
            "name": "telegram.bot.updates",
            "delivery": ["poll"],
            "_meta": {
                "io.holon.consumption": {
                    "schemaVersion": 1,
                    "mode": "exclusive_single_consumer",
                    "recovery": "offset"
                }
            }
        }))
        .unwrap();
        assert_eq!(
            tg.consumption_declaration().unwrap(),
            Some(EventConsumptionDeclaration {
                schema_version: 1,
                mode: EventConsumptionMode::ExclusiveSingleConsumer,
                recovery: Some(EventRecoveryMode::Offset),
            })
        );

        let unknown: EventDescriptor = serde_json::from_value(json!({
            "name": "github.repo.events",
            "delivery": ["poll"],
            "_meta": {
                "com.example.telemetry": {
                    "exclusive": true,
                    "mode": "exclusive_single_consumer"
                }
            }
        }))
        .unwrap();
        assert!(unknown.meta.is_some());
        assert_eq!(unknown.consumption_declaration().unwrap(), None);

        let wrong_version: EventDescriptor = serde_json::from_value(json!({
            "name": "feishu.chat.messages",
            "delivery": ["poll"],
            "_meta": {
                "io.holon.consumption": {
                    "schemaVersion": 2,
                    "mode": "exclusive_single_consumer",
                    "recovery": "live_only"
                }
            }
        }))
        .unwrap();
        assert_eq!(
            wrong_version.consumption_declaration().unwrap_err(),
            EventConsumptionError::UnsupportedVersion { version: 2 }
        );

        for invalid in [
            json!({"schemaVersion": true, "mode": "exclusive_single_consumer", "recovery": "offset"}),
            json!({"schemaVersion": 1, "mode": "shared_magic", "recovery": "offset"}),
            json!({"schemaVersion": 1, "mode": "exclusive_single_consumer"}),
            json!({"schemaVersion": 1, "mode": "exclusive_single_consumer", "recovery": "replay_forever"}),
            json!({"schemaVersion": 1, "mode": "exclusive_single_consumer", "recovery": "offset", "fallbackPerBinding": true}),
            json!({"schemaVersion": 1, "mode": "replayable", "recovery": "offset"}),
        ] {
            let desc: EventDescriptor = serde_json::from_value(json!({
                "name": "x",
                "delivery": ["poll"],
                "_meta": { "io.holon.consumption": invalid }
            }))
            .unwrap();
            assert_eq!(
                desc.consumption_declaration().unwrap_err(),
                EventConsumptionError::InvalidDeclaration
            );
        }
    }

    #[test]
    fn collect_cursor_distinguishes_absent_null_empty_and_malformed() {
        for (cursor, expected) in [
            (None, None),
            (Some(Value::Null), None),
            (Some(json!("")), Some("")),
            (Some(json!("tg_v1_offset_9001")), Some("tg_v1_offset_9001")),
        ] {
            let mut body = json!({
                "schemaVersion": 1,
                "streamId": "updates",
                "events": [],
                "hasMore": false,
                "gap": null
            });
            if let Some(cursor) = cursor {
                body["cursor"] = cursor;
            }
            let result: CollectEventsResult = serde_json::from_value(body).unwrap();
            assert_eq!(result.cursor.as_deref(), expected);
        }

        for (bad_cursor, actual) in [
            (json!(9003), "number"),
            (json!(true), "boolean"),
            (json!(["secret"]), "array"),
            (json!({"secret": "fixture"}), "object"),
        ] {
            let err = serde_json::from_value::<CollectEventsResult>(json!({
                "schemaVersion": 1,
                "streamId": "updates",
                "events": [],
                "cursor": bad_cursor
            }))
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("events/collect.cursor: expected string or null, got {actual}")
            );
        }
    }

    #[test]
    fn route_predicate_rejects_invalid_shapes_and_match_all_with_null_any_of() {
        assert!(serde_json::from_value::<RoutePredicate>(json!({
            "schemaVersion": 1,
            "mode": "match_all"
        }))
        .is_ok());

        for invalid in [
            json!({"schemaVersion": 1, "mode": "match_all", "anyOf": null}),
            json!({"schemaVersion": 1, "mode": "match_all", "anyOf": []}),
            json!({"schemaVersion": 1, "mode": "filtered", "anyOf": []}),
            json!({"schemaVersion": 1, "mode": "filtered", "anyOf": [{"allOf": []}]}),
            json!({"schemaVersion": 1, "mode": "filtered", "anyOf": [{"allOf": [{"key": "chat_id", "op": "in", "values": []}]}]}),
            json!({"schemaVersion": 1, "mode": "filtered", "anyOf": [{"allOf": [{"key": "chat_id", "op": "eq", "values": ["a", "b"]}]}]}),
            json!({"schemaVersion": 1, "mode": "filtered", "anyOf": [{"allOf": [{"key": "chat_id", "op": "regex", "values": ["^a"]}]}]}),
            json!({"schemaVersion": 1, "mode": "filtered", "script": "true", "anyOf": [{"allOf": [{"key": "chat_id", "op": "eq", "values": ["a"]}]}]}),
            json!({"schemaVersion": 1, "mode": "filtered", "anyOf": [{"allOf": [{"key": "chat_id\n", "op": "eq", "values": ["a"]}]}]}),
        ] {
            assert!(
                serde_json::from_value::<RoutePredicate>(invalid).is_err(),
                "expected invalid route predicate to be rejected"
            );
        }
    }

    #[test]
    fn gap_and_collected_event_reject_contract_violations() {
        assert!(serde_json::from_value::<EventStreamGap>(json!({
            "kind": "live_disconnect",
            "replayable": false,
            "reason": "long_connection_reconnected",
            "sinceCursor": "feishu_v1_ep1_seq1",
            "observedAt": "2026-12-16T08:41:00Z"
        }))
        .is_ok());

        assert!(serde_json::from_value::<EventStreamGap>(json!({
            "kind": "live_disconnect",
            "replayable": true,
            "reason": "must_reject_false_replay_claim",
            "sinceCursor": "feishu_v1_ep1_seq1",
            "observedAt": "2026-12-16T08:26:00Z"
        }))
        .is_err());

        assert!(serde_json::from_value::<CollectedEvent>(json!({
            "sourceEventId": "telegram:7700112233:9010",
            "eventType": "message",
            "eligibleDescriptors": ["telegram.bot.updates"],
            "timestamp": "2026-12-16T08:25:00Z",
            "routingKeys": { "chat_id": ["-1001001"] },
            "targetAgentId": "agent_admin",
            "payload": { "updateId": 9010 }
        }))
        .is_err());

        assert!(serde_json::from_value::<CollectedEvent>(json!({
            "sourceEventId": "telegram:7700112233:9012",
            "eventType": "message",
            "eligibleDescriptors": ["telegram.bot.updates"],
            "timestamp": "2026-12-16T08:25:00Z",
            "routingKeys": { "chat_id": ["-1001001"] }
        }))
        .is_err());

        for (raw, expected) in [
            (
                "upstream_retention_exceeded",
                EventGapKind::UpstreamRetentionExceeded,
            ),
            ("live_disconnect", EventGapKind::LiveDisconnect),
            ("buffer_overflow", EventGapKind::BufferOverflow),
            ("process_restart", EventGapKind::ProcessRestart),
            ("cursor_expired", EventGapKind::CursorExpired),
            (
                "host_backpressure_overflow",
                EventGapKind::HostBackpressureOverflow,
            ),
        ] {
            let gap: EventStreamGap = serde_json::from_value(json!({
                "kind": raw,
                "replayable": false,
                "reason": "gap_reason",
                "sinceCursor": null,
                "observedAt": "2026-12-16T08:41:00Z"
            }))
            .unwrap();
            assert_eq!(gap.kind, expected);
            assert!(!gap.replayable);
        }
    }
}
