//! Structured errors and transport failure markers shared by the MCP kernel.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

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
