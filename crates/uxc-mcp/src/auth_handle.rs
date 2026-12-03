//! Injectable authentication behaviour for MCP HTTP transports.
//!
//! The transport kernel stays free of host credential stores: refresh
//! eligibility, token refresh, and profile persistence flow through
//! [`HttpAuthHandle`]. Hosts (such as the UXC CLI) inject their own
//! disk-backed implementation; the kernel default performs no refresh and no
//! persistence so embedded callers never touch host credential storage.

use crate::profile::Profile;
use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;

/// Host-injectable authentication behaviour for MCP HTTP transports.
#[async_trait]
pub trait HttpAuthHandle: Send + Sync + std::fmt::Debug {
    /// Whether the given profile supports an OAuth-style refresh retry.
    fn supports_refresh_retry(&self, profile: Option<&Profile>) -> bool;

    /// Refresh an effective auth profile (OAuth or bootstrap-backed bearer).
    ///
    /// Returns `true` when the profile was refreshed.
    async fn refresh_effective_auth_profile(
        &self,
        profile: &mut Profile,
        client: &reqwest::Client,
        force: bool,
        oauth_skew_seconds: i64,
        endpoint_hint: Option<&str>,
    ) -> Result<bool>;

    /// Persist a refreshed profile to the host-owned credential store.
    async fn persist_profile_update(&self, profile: &Profile) -> Result<()>;
}

/// Kernel default auth handle: never refreshes and never persists.
///
/// Embedded callers supply their own behaviour; the UXC CLI injects its
/// disk-backed handle so `~/.uxc/` behaviour is preserved.
#[derive(Debug, Default)]
pub struct NoopHttpAuthHandle;

#[async_trait]
impl HttpAuthHandle for NoopHttpAuthHandle {
    fn supports_refresh_retry(&self, _profile: Option<&Profile>) -> bool {
        false
    }

    async fn refresh_effective_auth_profile(
        &self,
        _profile: &mut Profile,
        _client: &reqwest::Client,
        _force: bool,
        _oauth_skew_seconds: i64,
        _endpoint_hint: Option<&str>,
    ) -> Result<bool> {
        Ok(false)
    }

    async fn persist_profile_update(&self, _profile: &Profile) -> Result<()> {
        Ok(())
    }
}

/// Convenience constructor for the kernel no-op handle.
pub fn default_auth_handle() -> Arc<dyn HttpAuthHandle> {
    Arc::new(NoopHttpAuthHandle)
}
