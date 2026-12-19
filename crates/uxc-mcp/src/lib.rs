//! Dependency-light in-process MCP client for stdio and Streamable HTTP.
//!
//! The crate intentionally does not depend on the UXC CLI, daemon, auth store,
//! database, protocol adapters, or any of the other heavyweight integrations.
//! Applications embedding MCP should keep credentials in their own process and
//! provide refresh persistence through [`CredentialProvider`].

use async_trait::async_trait;
use std::fmt;
use std::sync::Arc;

pub mod auth_handle;
pub mod error;
pub mod http_client;
pub mod http_transport;
pub mod mcp;
pub mod oauth;
pub mod pool;
pub mod profile;
pub mod stdio_client;
mod stream_router;
#[cfg(all(test, unix))]
pub(crate) mod testing;
pub mod transport;
pub mod types;

pub use mcp::*;
pub use pool::{McpSessionPolicy, McpSessionPool, McpSessionSnapshot};

/// Authentication material supplied by an embedding application.
///
/// Values are kept in memory and are never serialized by the crate. The
/// optional `headers` map is useful for provider-specific API keys or other
/// non-standard authentication schemes.
#[derive(Clone, Default)]
pub struct ManagedCredentials {
    /// Bearer or API token.
    pub token: Option<String>,
    /// Basic-auth username, when required.
    pub username: Option<String>,
    /// Basic-auth password, when required.
    pub password: Option<String>,
    /// Provider-specific request headers.
    pub headers: Vec<(String, String)>,
    provider: Option<Arc<dyn CredentialProvider>>,
}

impl ManagedCredentials {
    /// Create bearer credentials held by the embedding application.
    pub fn bearer(token: impl Into<String>) -> Self {
        Self {
            token: Some(token.into()),
            ..Self::default()
        }
    }

    /// Create basic-auth credentials held by the embedding application.
    pub fn basic(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: Some(username.into()),
            password: Some(password.into()),
            ..Self::default()
        }
    }

    /// Attach a host-owned provider. It supplies current credentials before
    /// each HTTP send, replacing any static values configured here.
    pub fn with_provider<P>(mut self, provider: P) -> Self
    where
        P: CredentialProvider + 'static,
    {
        self.provider = Some(Arc::new(provider));
        self
    }

    /// Attach an already shared host-owned provider.
    pub fn with_shared_provider(mut self, provider: Arc<dyn CredentialProvider>) -> Self {
        self.provider = Some(provider);
        self
    }

    /// Return the host-owned provider, if one was attached.
    pub fn provider(&self) -> Option<Arc<dyn CredentialProvider>> {
        self.provider.clone()
    }
}

impl fmt::Debug for ManagedCredentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ManagedCredentials")
            .field("token", &self.token.as_ref().map(|_| "[redacted]"))
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[redacted]"))
            .field(
                "headers",
                &self
                    .headers
                    .iter()
                    .map(|(name, _)| name)
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// Host-owned credential lifecycle.
///
/// Implementations may refresh an access token and persist it in the host's
/// own secret manager. The MCP crate never chooses a storage location.
#[async_trait]
pub trait CredentialProvider: Send + Sync {
    /// Return the current credentials before an authenticated HTTP send.
    /// The host may renew and persist them here. Returned values replace the
    /// entire snapshot.
    async fn credentials(&self) -> Result<ManagedCredentials, CredentialError>;

    /// Return replacement credentials after an explicit HTTP 401.
    ///
    /// `rejected` is the snapshot used for that send. A host may force an
    /// OAuth refresh, or return a newer snapshot already refreshed by another
    /// caller. The host owns coordination and persistence. By default this
    /// only re-reads current credentials; it does not force a refresh.
    ///
    /// Return `Ok(None)` to opt out. On `None`, error, or no usable change to
    /// request authentication, the caller keeps the original 401. Otherwise
    /// it may replay once with the returned snapshot, without asking for
    /// credentials again. This hook is not called for 403 or transport errors.
    async fn refresh_after_unauthorized(
        &self,
        _rejected: &ManagedCredentials,
    ) -> Result<Option<ManagedCredentials>, CredentialError> {
        self.credentials().await.map(Some)
    }

    /// Observe client-refreshed credentials and persist them in host-owned
    /// storage. `uxc-client` also calls this as a best-effort notification
    /// before an authenticated replay, so implementations may see a snapshot
    /// already persisted by [`Self::refresh_after_unauthorized`].
    async fn on_refresh(&self, credentials: &ManagedCredentials) -> Result<(), CredentialError>;
}

/// Errors returned by a host credential provider.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    /// The provider could not produce usable credentials.
    #[error("credential provider failed: {0}")]
    Message(String),
}

impl From<String> for CredentialError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

impl From<&str> for CredentialError {
    fn from(message: &str) -> Self {
        Self::Message(message.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_redacts_secret_values() {
        let credentials = ManagedCredentials::bearer("secret-token");
        let debug = format!("{credentials:?}");
        assert!(!debug.contains("secret-token"));
        assert!(debug.contains("[redacted]"));
    }
}
