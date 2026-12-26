//! Structured errors and transport failure markers shared by the MCP kernel.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Closed scope classification for a contract v1 structured remote error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum McpRemoteErrorScope {
    Host,
    Stream,
    Subscription,
    Protocol,
}

/// Redacted contract v1 structured metadata parsed from JSON-RPC `error.data`.
///
/// Only populated when `error.data` is a closed object containing a valid
/// integer `schemaVersion == 1`, bounded `code`, closed `scope`, boolean
/// `retryable`, and optional non-negative integer `retryAfterMs`.
#[derive(Clone, PartialEq, Eq)]
pub struct McpStructuredRemoteError {
    /// Contract schema version (`1`).
    pub schema_version: u32,
    code: String,
    /// Failure ownership scope (`host`, `stream`, `subscription`, or `protocol`).
    pub scope: McpRemoteErrorScope,
    /// Whether the remote server reports this failure as retryable.
    pub retryable: bool,
    /// Optional suggested retry delay in milliseconds.
    pub retry_after_ms: Option<u64>,
}

impl McpStructuredRemoteError {
    /// Return a host-supplied error code only if it matches the server's
    /// validated `error.data.code`. An unknown code returns `None`.
    pub fn code<'a>(&self, known: &[&'a str]) -> Option<&'a str> {
        known.iter().copied().find(|&known| known == self.code)
    }
}

impl std::fmt::Debug for McpStructuredRemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpStructuredRemoteError")
            .field("schema_version", &self.schema_version)
            .field("scope", &self.scope)
            .field("retryable", &self.retryable)
            .field("retry_after_ms", &self.retry_after_ms)
            .finish_non_exhaustive()
    }
}

fn is_valid_remote_category(code: &str) -> bool {
    code.len() <= 64
        && code.as_bytes().first().is_some_and(u8::is_ascii_uppercase)
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn parse_structured_remote_error(data: Option<&Value>) -> Option<McpStructuredRemoteError> {
    let obj = data?.as_object()?;
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "schemaVersion" | "code" | "scope" | "retryable" | "retryAfterMs"
        ) {
            return None;
        }
    }
    let schema_version = match obj.get("schemaVersion")? {
        Value::Number(n) if n.as_u64() == Some(1) => 1,
        _ => return None,
    };
    let code = obj
        .get("code")
        .and_then(Value::as_str)
        .filter(|code| is_valid_remote_category(code))?
        .to_owned();
    let scope = match obj.get("scope").and_then(Value::as_str)? {
        "host" => McpRemoteErrorScope::Host,
        "stream" => McpRemoteErrorScope::Stream,
        "subscription" => McpRemoteErrorScope::Subscription,
        "protocol" => McpRemoteErrorScope::Protocol,
        _ => return None,
    };
    let retryable = obj.get("retryable").and_then(Value::as_bool)?;
    let retry_after_ms = match obj.get("retryAfterMs") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => Some(n.as_u64()?),
        Some(_) => return None,
    };
    Some(McpStructuredRemoteError {
        schema_version,
        code,
        scope,
        retryable,
        retry_after_ms,
    })
}

/// Redacted, machine-readable metadata from an embedded MCP response.
///
/// The server's category is a diagnostic hint, not an authenticated assertion.
/// The embedded API only returns a match from a host-provided allowlist.
#[derive(Clone, PartialEq, Eq)]
pub struct McpRemoteFailure {
    pub(crate) json_rpc_code: Option<i64>,
    pub(crate) category: Option<String>,
    pub(crate) structured: Option<McpStructuredRemoteError>,
    pub(crate) http_status: Option<u16>,
    pub(crate) session_expired: bool,
    pub(crate) message: Option<McpStreamRejectionMessage>,
}

impl std::error::Error for McpRemoteFailure {}

impl McpRemoteFailure {
    pub(crate) fn rpc(
        code: i64,
        data: Option<&Value>,
        status: Option<reqwest::StatusCode>,
    ) -> Self {
        let category = data
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
            .filter(|code| is_valid_remote_category(code))
            .map(str::to_owned);
        let structured = parse_structured_remote_error(data);
        Self {
            json_rpc_code: Some(code),
            category,
            structured,
            http_status: status.map(|status| status.as_u16()),
            session_expired: false,
            message: None,
        }
    }

    pub(crate) fn http(status: reqwest::StatusCode, session_expired: bool) -> Self {
        Self {
            json_rpc_code: None,
            category: None,
            structured: None,
            http_status: Some(status.as_u16()),
            session_expired,
            message: None,
        }
    }

    /// Retain the untrusted `error.message` of an `events/stream` request
    /// the server rejected before the active confirmation.
    pub(crate) fn with_stream_rejection_message(mut self, message: &str) -> Self {
        self.message = Some(McpStreamRejectionMessage::new(message));
        self
    }
}

/// Untrusted `error.message` from an `events/stream` request that the server
/// rejected before the active confirmation.
///
/// The text is server-controlled and may carry credentials. It is omitted
/// from `Debug` and `Display`; read it only through
/// [`McpError::stream_rejection_message`](crate::McpError::stream_rejection_message)
/// and sanitize it before display or storage.
#[derive(Clone, PartialEq, Eq)]
pub struct McpStreamRejectionMessage(String);

impl McpStreamRejectionMessage {
    pub(crate) fn new(message: &str) -> Self {
        Self(message.to_owned())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for McpStreamRejectionMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpStreamRejectionMessage")
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for McpRemoteFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpRemoteFailure")
            .field("json_rpc_code", &self.json_rpc_code)
            .field("http_status", &self.http_status)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for McpRemoteFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if matches!(self.http_status, Some(401 | 403)) {
            return f.write_str("MCP authentication failed");
        }
        if self.session_expired {
            return f.write_str("MCP session disconnected");
        }
        if let Some(code) = self.json_rpc_code {
            write!(f, "MCP protocol error (JSON-RPC code: Some({code}))")
        } else if let Some(status) = self.http_status {
            write!(f, "MCP HTTP status {status}")
        } else {
            f.write_str("MCP protocol error")
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StructuredErrorPayload {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

#[derive(Debug, Clone, thiserror::Error, Serialize, Deserialize)]
#[error("{message}")]
pub struct StructuredError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl StructuredError {
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        details: Option<Value>,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details,
        }
    }

    pub fn payload(&self) -> StructuredErrorPayload {
        StructuredErrorPayload {
            code: self.code.clone(),
            message: self.message.clone(),
            details: self.details.clone(),
        }
    }
}

pub fn structured_error_from_anyhow(err: &anyhow::Error) -> Option<StructuredErrorPayload> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<StructuredError>())
        .map(StructuredError::payload)
}

pub fn structured_error_from_jsonrpc_error(
    code: i64,
    message: &str,
    data: Option<&Value>,
    fallback_code: &str,
) -> StructuredError {
    // This is the legacy adapter/CLI output. Embedded clients use
    // McpRemoteFailure directly and do not infer provenance from these details.
    match data.cloned() {
        Some(Value::Object(mut obj)) => {
            let structured_code = obj
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or(fallback_code)
                .to_string();
            let structured_message = obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or(message)
                .to_string();
            obj.entry("jsonrpc_code".to_string()).or_insert(json!(code));
            obj.entry("jsonrpc_message".to_string())
                .or_insert(json!(message));
            StructuredError::new(
                structured_code,
                structured_message,
                Some(Value::Object(obj)),
            )
        }
        Some(other) => StructuredError::new(
            fallback_code,
            message,
            Some(json!({
                "jsonrpc_code": code,
                "jsonrpc_message": message,
                "data": other,
            })),
        ),
        None => StructuredError::new(
            fallback_code,
            message,
            Some(json!({
                "jsonrpc_code": code,
                "jsonrpc_message": message,
            })),
        ),
    }
}

/// OAuth authentication failures surfaced by MCP HTTP transports.
///
/// The kernel cannot depend on host error enums (such as the UXC CLI error
/// type); hosts map these variants onto their own error surfaces.
#[derive(Debug, thiserror::Error)]
pub enum McpAuthError {
    #[error("OAuth required: {0}")]
    OAuthRequired(String),
    #[error("OAuth refresh failed: {0}")]
    OAuthRefreshFailed(String),
    #[error("OAuth scope insufficient: {0}")]
    OAuthScopeInsufficient(String),
}

// Internal markers preserve the information the embedded API needs without
// parsing adapter diagnostics or exposing their contents to callers.
#[derive(Debug, thiserror::Error)]
pub enum TransportFailure {
    #[error("MCP authentication failed")]
    Authentication,
    #[error("MCP stdio request timed out after {0}ms: {1}")]
    StdioTimeout(u128, String),
    #[error("{0}")]
    StdioDisconnected(String),
    #[error("MCP HTTP status {0}")]
    HttpStatus(reqwest::StatusCode),
    #[error("MCP session expired")]
    SessionExpired,
    #[error("MCP JSON-RPC error {0}")]
    Rpc(i64),
}
