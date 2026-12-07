//! Host-managed authentication state shared by OpenAPI, GraphQL, and JSON-RPC
//! adapters.
//!
//! Supports both embedder-first [`ManagedCredentials`] (backed by a host
//! [`uxc_mcp::CredentialProvider`]) and UXC CLI [`Profile`] + [`HttpAuthHandle`]. Never
//! touches `~/.uxc/` or any disk credential store on its own.

use anyhow::Result;
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use std::fmt;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Mutex;
use uxc_mcp::auth_handle::{default_auth_handle, HttpAuthHandle};
use uxc_mcp::profile::{
    resolve_profile_operation_request_auth, resolve_profile_request_auth_with_context,
    AuthRequestContext, Profile, ResolvedRequestAuth,
};
use uxc_mcp::{CredentialError, ManagedCredentials};

/// Embedder-facing authentication configuration for [`crate::UxcClient`].
#[derive(Clone, Default)]
pub enum ClientAuth {
    #[default]
    Anonymous,
    Managed(ManagedCredentials),
}

impl fmt::Debug for ClientAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Anonymous => write!(f, "ClientAuth::Anonymous"),
            Self::Managed(creds) => f.debug_tuple("ClientAuth::Managed").field(creds).finish(),
        }
    }
}

/// Snapshot of effective auth material resolved for a single HTTP attempt.
#[derive(Clone)]
pub(crate) enum ActiveAuthSnapshot {
    None,
    Profile(Box<Profile>),
    Managed(ManagedCredentials),
}

impl ActiveAuthSnapshot {
    pub(crate) fn resolve_request_auth(
        &self,
        method: &str,
        url: &str,
        is_operation: bool,
    ) -> Result<ResolvedRequestAuth> {
        match self {
            Self::None => Ok(ResolvedRequestAuth {
                url: url.to_string(),
                headers: Vec::new(),
            }),
            Self::Profile(profile) => {
                let context = AuthRequestContext::new(method, url);
                if is_operation {
                    resolve_profile_operation_request_auth(&context, profile)
                } else {
                    resolve_profile_request_auth_with_context(&context, profile)
                }
            }
            Self::Managed(creds) => Ok(resolve_managed_request_auth(url, creds)),
        }
    }
}

/// Convert host-supplied [`ManagedCredentials`] into HTTP headers.
pub(crate) fn resolve_managed_request_auth(
    url: &str,
    creds: &ManagedCredentials,
) -> ResolvedRequestAuth {
    let mut headers = Vec::new();
    if let Some(token) = creds.token.as_deref().filter(|v| !v.is_empty()) {
        headers.push(("authorization".to_string(), format!("Bearer {token}")));
    } else if let (Some(username), Some(password)) = (
        creds.username.as_deref().filter(|v| !v.is_empty()),
        creds.password.as_deref(),
    ) {
        let encoded = BASE64_STANDARD.encode(format!("{username}:{password}"));
        headers.push(("authorization".to_string(), format!("Basic {encoded}")));
    }
    for (name, value) in &creds.headers {
        if !name.trim().is_empty() {
            headers.push((name.clone(), value.clone()));
        }
    }
    ResolvedRequestAuth {
        url: url.to_string(),
        headers,
    }
}

fn extract_managed_secrets(creds: &ManagedCredentials, out: &mut Vec<String>) {
    if let Some(token) = creds.token.as_deref().filter(|s| !s.is_empty()) {
        out.push(token.to_string());
    }
    if let Some(password) = creds.password.as_deref().filter(|s| !s.is_empty()) {
        out.push(password.to_string());
    }
    if let (Some(username), Some(password)) = (
        creds.username.as_deref().filter(|s| !s.is_empty()),
        creds.password.as_deref(),
    ) {
        out.push(BASE64_STANDARD.encode(format!("{username}:{password}")));
    }
    for (_, value) in &creds.headers {
        if !value.is_empty() {
            out.push(value.clone());
        }
    }
}

/// Shared authentication engine embedded inside each protocol adapter.
pub(crate) struct AdapterAuthState {
    auth_profile: Option<Profile>,
    runtime_auth_profile: Arc<Mutex<Option<Profile>>>,
    auth_handle: Arc<dyn HttpAuthHandle>,
    managed_credentials: Option<ManagedCredentials>,
    refresh_lock: Arc<Mutex<()>>,
    observed_secrets: Arc<StdMutex<Vec<String>>>,
}

impl AdapterAuthState {
    pub(crate) fn new() -> Self {
        Self {
            auth_profile: None,
            runtime_auth_profile: Arc::new(Mutex::new(None)),
            auth_handle: default_auth_handle(),
            managed_credentials: None,
            refresh_lock: Arc::new(Mutex::new(())),
            observed_secrets: Arc::new(StdMutex::new(Vec::new())),
        }
    }

    pub(crate) fn set_profile(&mut self, profile: Profile) {
        self.record_profile_secrets(&profile);
        self.auth_profile = Some(profile);
    }

    pub(crate) fn set_auth_handle(&mut self, handle: Arc<dyn HttpAuthHandle>) {
        self.auth_handle = handle;
    }

    pub(crate) fn set_managed_credentials(&mut self, credentials: ManagedCredentials) {
        self.record_managed_secrets(&credentials);
        self.managed_credentials = Some(credentials);
    }

    fn record_managed_secrets(&self, creds: &ManagedCredentials) {
        if let Ok(mut guard) = self.observed_secrets.lock() {
            extract_managed_secrets(creds, &mut guard);
            guard.sort();
            guard.dedup();
        }
    }

    fn record_profile_secrets(&self, profile: &Profile) {
        if let Ok(mut guard) = self.observed_secrets.lock() {
            if !profile.api_key.is_empty() {
                guard.push(profile.api_key.clone());
            }
            guard.sort();
            guard.dedup();
        }
    }

    pub(crate) fn observed_secrets(&self) -> Vec<String> {
        self.observed_secrets
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    async fn effective_profile(&self) -> Option<Profile> {
        self.runtime_auth_profile
            .lock()
            .await
            .clone()
            .or_else(|| self.auth_profile.clone())
    }

    async fn set_effective_profile(&self, profile: Profile) {
        self.record_profile_secrets(&profile);
        *self.runtime_auth_profile.lock().await = Some(profile);
    }

    async fn load_snapshot(
        &self,
        client: &reqwest::Client,
        force: bool,
        endpoint_hint: Option<&str>,
    ) -> Result<ActiveAuthSnapshot> {
        if let Some(managed) = &self.managed_credentials {
            if let Some(provider) = managed.provider() {
                let fresh = provider
                    .credentials()
                    .await
                    .map_err(|_| CredentialError::from("host could not supply credentials"))?;
                self.record_managed_secrets(&fresh);
                return Ok(ActiveAuthSnapshot::Managed(fresh));
            }
            return Ok(ActiveAuthSnapshot::Managed(managed.clone()));
        }

        let _refresh_guard = self.refresh_lock.lock().await;
        let mut profile = self.effective_profile().await;
        if let Some(active) = profile.as_mut() {
            let refreshed = self
                .auth_handle
                .refresh_effective_auth_profile(active, client, force, 60, endpoint_hint)
                .await?;
            if refreshed {
                self.auth_handle.persist_profile_update(active).await?;
                self.set_effective_profile(active.clone()).await;
            }
        }
        Ok(match profile {
            Some(p) => ActiveAuthSnapshot::Profile(Box::new(p)),
            None => ActiveAuthSnapshot::None,
        })
    }

    /// Execute an HTTP request with automatic pre-send credential fetch and
    /// single-attempt 401 refresh retry (for both host [`CredentialProvider`]
    /// and CLI [`HttpAuthHandle`]).
    #[cfg(any(feature = "openapi", feature = "graphql", feature = "jsonrpc"))]
    pub(crate) async fn send_with_auth_retry<F>(
        &self,
        transport: &crate::http::HttpTransport,
        endpoint_hint: &str,
        build_request: F,
    ) -> Result<reqwest::Response>
    where
        F: Fn(&ActiveAuthSnapshot) -> Result<reqwest::RequestBuilder>,
    {
        let client = transport.client();
        let snapshot = self
            .load_snapshot(client, false, Some(endpoint_hint))
            .await?;
        let mut response = transport.send(build_request(&snapshot)?).await?;

        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            match &snapshot {
                ActiveAuthSnapshot::Managed(prev) => {
                    if let Some(provider) = self
                        .managed_credentials
                        .as_ref()
                        .and_then(ManagedCredentials::provider)
                    {
                        let next = {
                            let _refresh_guard = self.refresh_lock.lock().await;
                            match provider.refresh_after_unauthorized(prev).await {
                                Ok(Some(refreshed)) => {
                                    self.record_managed_secrets(&refreshed);
                                    let old = resolve_managed_request_auth(endpoint_hint, prev);
                                    let new =
                                        resolve_managed_request_auth(endpoint_hint, &refreshed);
                                    if new.has_replacement_headers(&old) {
                                        // Preserve the existing observer callback.
                                        let _ = provider.on_refresh(&refreshed).await;
                                        Some(refreshed)
                                    } else {
                                        None
                                    }
                                }
                                Ok(None) | Err(_) => None,
                            }
                        };
                        if let Some(refreshed) = next {
                            let next = ActiveAuthSnapshot::Managed(refreshed);
                            response = transport.send(build_request(&next)?).await?;
                        }
                    }
                }
                ActiveAuthSnapshot::Profile(profile)
                    if self.auth_handle.supports_refresh_retry(Some(profile)) =>
                {
                    let refreshed = self
                        .load_snapshot(client, true, Some(endpoint_hint))
                        .await?;
                    response = transport.send(build_request(&refreshed)?).await?;
                }
                _ => {}
            }
        }

        Ok(response)
    }

    pub(crate) fn apply_resolved_headers(
        mut req: reqwest::RequestBuilder,
        resolved: &ResolvedRequestAuth,
    ) -> reqwest::RequestBuilder {
        for (name, value) in &resolved.headers {
            req = req.header(name, value);
        }
        req
    }
}

#[cfg(all(
    test,
    any(feature = "openapi", feature = "graphql", feature = "jsonrpc")
))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use uxc_mcp::CredentialProvider;

    struct Provider {
        replacement: Result<Option<ManagedCredentials>, &'static str>,
        reads: AtomicUsize,
        refreshes: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl CredentialProvider for Provider {
        async fn credentials(&self) -> Result<ManagedCredentials, CredentialError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            Ok(ManagedCredentials::bearer("rejected"))
        }

        async fn refresh_after_unauthorized(
            &self,
            rejected: &ManagedCredentials,
        ) -> Result<Option<ManagedCredentials>, CredentialError> {
            self.refreshes.fetch_add(1, Ordering::Relaxed);
            assert!(rejected.token.as_deref() == Some("rejected"));
            self.replacement.clone().map_err(CredentialError::from)
        }

        async fn on_refresh(&self, _: &ManagedCredentials) -> Result<(), CredentialError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn managed_401_refresh_replays_once_only_with_changed_auth() {
        let changed = || Ok(Some(ManagedCredentials::bearer("replacement")));
        let mut unchanged = ManagedCredentials::bearer("rejected");
        unchanged.password = Some("unused".to_owned());
        for (first_status, replacement, retry_status) in [
            (401, changed(), Some(200)),
            (401, changed(), Some(401)),
            (401, Ok(None), None),
            (401, Err("private provider diagnostic"), None),
            (401, Ok(Some(unchanged)), None),
            (401, Ok(Some(ManagedCredentials::default())), None),
            (
                401,
                Ok(Some(ManagedCredentials::bearer("bad\nvalue"))),
                None,
            ),
            (403, changed(), None),
        ] {
            let mut server = mockito::Server::new_async().await;
            let first = server
                .mock("POST", "/")
                .match_header("authorization", "Bearer rejected")
                .match_body("fixed request")
                .with_status(first_status)
                .expect(1)
                .create_async()
                .await;
            let retry = server
                .mock("POST", "/")
                .match_header("authorization", "Bearer replacement")
                .match_body("fixed request")
                .with_status(retry_status.unwrap_or(200))
                .expect(usize::from(retry_status.is_some()))
                .create_async()
                .await;
            let provider = Arc::new(Provider {
                replacement,
                reads: AtomicUsize::new(0),
                refreshes: AtomicUsize::new(0),
            });
            let mut auth = AdapterAuthState::new();
            auth.set_managed_credentials(
                ManagedCredentials::default().with_shared_provider(provider.clone()),
            );
            let url = server.url();
            let transport = crate::http::HttpTransport::legacy("auth test");
            let client = transport.client();
            let response = auth
                .send_with_auth_retry(&transport, &url, |snapshot| {
                    let resolved = snapshot.resolve_request_auth("POST", &url, true)?;
                    Ok(AdapterAuthState::apply_resolved_headers(
                        client.post(&resolved.url).body("fixed request"),
                        &resolved,
                    ))
                })
                .await
                .unwrap();
            assert_eq!(
                response.status().as_u16(),
                retry_status.unwrap_or(first_status) as u16
            );
            assert_eq!(provider.reads.load(Ordering::Relaxed), 1);
            assert_eq!(
                provider.refreshes.load(Ordering::Relaxed),
                usize::from(first_status == 401)
            );
            first.assert_async().await;
            retry.assert_async().await;
        }
    }
}
