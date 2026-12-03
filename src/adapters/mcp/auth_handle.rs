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

pub use uxc_mcp::auth_handle::HttpAuthHandle;

/// Default CLI auth handle backed by `~/.uxc/` profile storage.
#[derive(Debug, Default)]
pub struct DiskHttpAuthHandle;

#[async_trait]
impl uxc_mcp::auth_handle::HttpAuthHandle for DiskHttpAuthHandle {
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
        .map_err(map_disk_auth_error)
    }

    async fn persist_profile_update(&self, profile: &Profile) -> Result<()> {
        persist_profile_update(profile).await
    }
}

/// Map OAuth `UxcError` variants carried by disk-backed refresh failures onto
/// the kernel's `McpAuthError` so transport probe classification and CLI exit
/// codes keep working across the crate boundary.
fn map_disk_auth_error(err: anyhow::Error) -> anyhow::Error {
    use uxc_mcp::error::McpAuthError;

    match err
        .chain()
        .find_map(|cause| cause.downcast_ref::<crate::error::UxcError>())
        .and_then(|uxc_err| match uxc_err {
            crate::error::UxcError::OAuthRequired(message) => {
                Some(McpAuthError::OAuthRequired(message.clone()))
            }
            crate::error::UxcError::OAuthRefreshFailed(message) => {
                Some(McpAuthError::OAuthRefreshFailed(message.clone()))
            }
            crate::error::UxcError::OAuthScopeInsufficient(message) => {
                Some(McpAuthError::OAuthScopeInsufficient(message.clone()))
            }
            _ => None,
        }) {
        Some(mapped) => err.context(mapped),
        None => err,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::mcp::http_transport::{
        McpHttpTransport, ProbeAuthFailureCode, ProbeInitializeOutcome,
    };
    use uxc_mcp::http_transport::McpHttpMode;
    use uxc_mcp::profile::{AuthType, OAuthFlow, OAuthProfile};

    fn now_unix() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    #[tokio::test]
    async fn oauth_request_refreshes_before_expiry_and_uses_new_token() {
        let mut server = mockito::Server::new_async().await;
        let token_endpoint = format!("{}/token", server.url());

        let _refresh_mock = server
            .mock("POST", "/token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "access_token":"refreshed-token",
                    "token_type":"Bearer",
                    "expires_in":3600,
                    "refresh_token":"refresh-2"
                }"#,
            )
            .create_async()
            .await;

        let _request_mock = server
            .mock("POST", "/")
            .match_header("authorization", "Bearer refreshed-token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#)
            .create_async()
            .await;

        let mut profile = Profile::new(String::new(), AuthType::OAuth);
        profile.oauth = Some(OAuthProfile {
            token_endpoint: Some(token_endpoint),
            refresh_token: Some("refresh-1".to_string()),
            access_token: Some("stale-token".to_string()),
            token_type: Some("Bearer".to_string()),
            expires_at: Some(now_unix() - 10),
            oauth_flow: Some(OAuthFlow::DeviceCode),
            ..Default::default()
        });

        let transport = McpHttpTransport::with_auth_handle(
            server.url(),
            Some(profile),
            std::time::Duration::from_secs(30),
            disk_auth_handle(),
        )
        .unwrap();
        let result = transport.send_request("test", None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn probe_initialize_oauth_401_refreshes_and_succeeds() {
        let mut server = mockito::Server::new_async().await;
        let endpoint = format!("{}/mcp", server.url());
        let token_endpoint = format!("{}/token", server.url());

        let _first = server
            .mock("POST", "/mcp")
            .match_header("authorization", "Bearer old-token")
            .with_status(401)
            .with_body(r#"{"error":"invalid_token","error_description":"Invalid access token"}"#)
            .create_async()
            .await;
        let _refresh = server
            .mock("POST", "/token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "access_token":"new-token",
                    "token_type":"Bearer",
                    "expires_in":3600,
                    "refresh_token":"refresh-2"
                }"#,
            )
            .create_async()
            .await;
        let _retry = server
            .mock("POST", "/mcp")
            .match_header("authorization", "Bearer new-token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "protocolVersion":"2024-11-05",
                    "capabilities":{},
                    "serverInfo":{"name":"test","version":"1.0"}
                }
            }"#,
            )
            .create_async()
            .await;

        let mut profile = Profile::new(String::new(), AuthType::OAuth);
        profile.oauth = Some(OAuthProfile {
            token_endpoint: Some(token_endpoint),
            refresh_token: Some("refresh-1".to_string()),
            access_token: Some("old-token".to_string()),
            token_type: Some("Bearer".to_string()),
            expires_at: Some(now_unix() + 600),
            oauth_flow: Some(OAuthFlow::AuthorizationCode),
            ..Default::default()
        });

        let result = McpHttpTransport::probe_initialize_with_reason_with_handle(
            &endpoint,
            Some(profile),
            disk_auth_handle(),
        )
        .await;
        assert!(matches!(
            result.unwrap(),
            ProbeInitializeOutcome::Success(McpHttpMode::LegacyStreamableHttp)
        ));
    }

    #[tokio::test]
    async fn probe_initialize_oauth_401_refresh_failed_returns_auth_failed() {
        let mut server = mockito::Server::new_async().await;
        let endpoint = format!("{}/mcp", server.url());
        let token_endpoint = format!("{}/token", server.url());

        let _first = server
            .mock("POST", "/mcp")
            .match_header("authorization", "Bearer old-token")
            .with_status(401)
            .with_body(r#"{"error":"invalid_token","error_description":"Invalid access token"}"#)
            .create_async()
            .await;
        let _refresh = server
            .mock("POST", "/token")
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(r#"{"error":"invalid_grant","error_description":"bad grant"}"#)
            .create_async()
            .await;

        let mut profile = Profile::new(String::new(), AuthType::OAuth);
        profile.oauth = Some(OAuthProfile {
            token_endpoint: Some(token_endpoint),
            refresh_token: Some("refresh-1".to_string()),
            access_token: Some("old-token".to_string()),
            token_type: Some("Bearer".to_string()),
            expires_at: Some(now_unix() + 600),
            oauth_flow: Some(OAuthFlow::AuthorizationCode),
            ..Default::default()
        });

        let result = McpHttpTransport::probe_initialize_with_reason_with_handle(
            &endpoint,
            Some(profile),
            disk_auth_handle(),
        )
        .await;
        match result.unwrap() {
            ProbeInitializeOutcome::AuthFailed(failure) => {
                assert_eq!(failure.code, ProbeAuthFailureCode::OAuthRefreshFailed);
                assert!(failure.message.contains("OAuth refresh failed"));
            }
            other => panic!("expected AuthFailed outcome, got {:?}", other),
        }
    }
}
