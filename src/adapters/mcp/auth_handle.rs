//! Injectable authentication behaviour for MCP HTTP transports.
//!
//! The transport kernel stays free of direct `crate::auth` behaviour calls:
//! refresh eligibility, token refresh, and profile persistence flow through
//! [`HttpAuthHandle`]. The CLI uses the disk-backed default implementation,
//! while embedded callers can inject their own behaviour in later steps.

use crate::auth::{self, Profile};
use anyhow::{Context, Result};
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

/// Default CLI auth handle backed by `~/.uxc/` profile storage.
#[derive(Debug, Default)]
pub struct DiskHttpAuthHandle;

#[async_trait]
impl HttpAuthHandle for DiskHttpAuthHandle {
    fn supports_refresh_retry(&self, profile: Option<&Profile>) -> bool {
        auth::supports_refresh_retry(profile)
    }

    async fn refresh_effective_auth_profile(
        &self,
        profile: &mut Profile,
        client: &reqwest::Client,
        force: bool,
        oauth_skew_seconds: i64,
        endpoint_hint: Option<&str>,
    ) -> Result<bool> {
        auth::refresh_effective_auth_profile(
            profile,
            client,
            force,
            oauth_skew_seconds,
            endpoint_hint,
        )
        .await
    }

    async fn persist_profile_update(&self, profile: &Profile) -> Result<()> {
        persist_profile_update(profile).await
    }
}

/// Convenience constructor for the default disk-backed handle.
pub fn disk_auth_handle() -> Arc<dyn HttpAuthHandle> {
    Arc::new(DiskHttpAuthHandle)
}

async fn persist_profile_update(profile: &Profile) -> Result<()> {
    use crate::auth::Profiles;

    let Some(profile_name) = profile.name.clone() else {
        return Ok(());
    };

    let mut stored = profile.clone();
    stored.name = None;

    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut profiles = Profiles::load_profiles()?;
        profiles.set_profile(profile_name, stored)?;
        profiles.save_profiles()?;
        Ok(())
    })
    .await
    .context("Failed to persist refreshed OAuth profile")??;

    Ok(())
}
