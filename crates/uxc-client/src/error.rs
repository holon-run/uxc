//! Structured errors and secret redaction for embedded schema API clients.

use thiserror::Error;

/// Low-level adapter errors preserved across the crate boundary so hosts (such
/// as the UXC CLI) can map them to their own exit codes without parsing prose.
#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("Schema retrieval failed: {0}")]
    SchemaRetrievalFailed(String),

    #[error("Operation not found: {0}")]
    OperationNotFound(String),

    #[error("Invalid arguments: {0}")]
    InvalidArguments(String),

    #[error("HTTP error {status_code}: {message}")]
    HttpError { status_code: u16, message: String },
}

/// Sanitized high-level errors returned by [`crate::UxcClient`].
///
/// Secret values from [`uxc_mcp::ManagedCredentials`] are always scrubbed
/// before constructing any variant.
#[derive(Debug, Error)]
pub enum ClientError {
    #[error("client configuration error: {0}")]
    Configuration(String),

    #[error("authentication failed")]
    Authentication,

    #[error("request timed out")]
    Timeout,

    #[error("upstream rate limited")]
    RateLimited,

    #[error("operation not found: {0}")]
    OperationNotFound(String),

    #[error("invalid arguments: {0}")]
    InvalidArguments(String),

    #[error("upstream error (status={status:?}): {message}")]
    Upstream {
        status: Option<u16>,
        message: String,
    },
}

/// Scrub any known secret values from diagnostic text so credentials never leak
/// into error surfaces or logs.
pub fn redact_secrets(message: &str, secrets: &[String]) -> String {
    let mut sanitized = message.to_string();
    for secret in secrets {
        if !secret.is_empty() && sanitized.contains(secret.as_str()) {
            sanitized = sanitized.replace(secret.as_str(), "[redacted]");
        }
    }
    sanitized
}
