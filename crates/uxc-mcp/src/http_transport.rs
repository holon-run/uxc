//! MCP HTTP transport for communicating with MCP servers over HTTP/HTTPS

#![allow(dead_code)]

use crate::auth_handle::{default_auth_handle, HttpAuthHandle};
use crate::error::TransportFailure;
use crate::error::{
    structured_error_from_anyhow, structured_error_from_jsonrpc_error, McpAuthError,
    McpRemoteFailure, StructuredError, StructuredErrorPayload,
};
use crate::http_client::build_resilient_http_client;
use crate::oauth::parse_resource_metadata_from_www_authenticate;
use crate::profile::{AuthHeader, AuthType, Profile};
use crate::stream_router::{
    NotificationDisposition, RoutedStream, StreamCancelHook, StreamEnd, StreamRouter,
};
use crate::types::*;
use crate::ManagedCredentials;
use anyhow::{bail, Context, Result};
use base64::Engine;
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::Client;
use serde_json::{json, Value as JsonValue};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

const PROBE_TIMEOUT_SECS: u64 = 10;
const MAX_STREAM_BODY_BYTES: usize = 1024 * 1024;
const MAX_BUFFERED_NOTIFICATIONS: usize = 64;
const LEGACY_SSE_STREAM_TIMEOUT_SECS: u64 = 60 * 60 * 24;
const LEGACY_SSE_RESPONSE_TIMEOUT_SECS: u64 = 30;

/// Cancellation of one `events/stream` response reader.
///
/// A stream can be released before its reader is spawned: another thread may
/// close the client, or a frame routed from a different response may overflow
/// the mailbox between registration and spawn. A cancellation that arrives
/// first is remembered and applied to the handle once it is published, so no
/// reader is left waiting on a response nobody reads.
#[derive(Default)]
struct ReaderAbort(std::sync::Mutex<ReaderAbortState>);

enum ReaderAbortState {
    /// The reader is not spawned yet, or runs with this handle.
    Running(Option<tokio::task::AbortHandle>),
    /// Cancellation was requested; a handle published later is aborted at
    /// once.
    Cancelled,
}

impl Default for ReaderAbortState {
    fn default() -> Self {
        Self::Running(None)
    }
}

impl ReaderAbort {
    fn cancel(&self) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let ReaderAbortState::Running(Some(handle)) =
            std::mem::replace(&mut *state, ReaderAbortState::Cancelled)
        {
            handle.abort();
        }
    }

    /// Hand over the handle of the spawned reader.
    fn publish(&self, handle: tokio::task::AbortHandle) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &mut *state {
            ReaderAbortState::Running(slot) => *slot = Some(handle),
            ReaderAbortState::Cancelled => handle.abort(),
        }
    }
}

pub(crate) fn managed_credentials_are_usable(credentials: &ManagedCredentials) -> bool {
    credentials.token.as_deref().is_some_and(|s| !s.is_empty())
        || matches!(
            (&credentials.username, &credentials.password),
            (Some(username), Some(password)) if !username.is_empty() || !password.is_empty()
        )
        || !credentials.headers.is_empty()
}

fn profile_from_managed(credentials: &ManagedCredentials) -> Profile {
    let (api_key, auth_type) = match (&credentials.username, &credentials.password) {
        (Some(username), Some(password)) => (format!("{username}:{password}"), AuthType::Basic),
        _ => (
            credentials.token.clone().unwrap_or_default(),
            AuthType::Bearer,
        ),
    };
    let mut profile = Profile::new(api_key, auth_type);
    if !credentials.headers.is_empty() {
        profile.auth_type = AuthType::ApiKey;
        profile.auth_headers = Some(
            credentials
                .headers
                .iter()
                .map(|(name, value)| AuthHeader {
                    name: name.clone(),
                    template: value.clone(),
                })
                .collect(),
        );
    }
    profile
}

type PendingResponse = tokio::sync::oneshot::Sender<Result<JsonValue, PendingResponseError>>;
type PendingResponses = Arc<Mutex<HashMap<RequestId, PendingResponse>>>;

#[derive(Debug, Clone)]
enum PendingResponseError {
    Message(String),
    Structured(StructuredErrorPayload),
}

impl PendingResponseError {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::Message(message) => anyhow::Error::msg(message),
            Self::Structured(payload) => {
                StructuredError::new(payload.code, payload.message, payload.details).into()
            }
        }
    }
}

/// MCP HTTP transport mode selected during endpoint probing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpHttpMode {
    ModernStreamableHttp,
    LegacyStreamableHttp,
    LegacySse,
}

/// Resolved MCP HTTP endpoint plus the transport mode required to talk to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMcpHttpTransport {
    pub mode: McpHttpMode,
    pub connect_url: String,
}

impl ResolvedMcpHttpTransport {
    pub fn new(mode: McpHttpMode, connect_url: String) -> Self {
        Self { mode, connect_url }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeInitializeOutcome {
    Success(McpHttpMode),
    NotMcp(String),
    AuthFailed(ProbeAuthFailure),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeAuthFailure {
    pub code: ProbeAuthFailureCode,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeAuthFailureCode {
    OAuthRequired,
    OAuthRefreshFailed,
}

/// MCP HTTP transport client
#[derive(Debug)]
pub struct McpHttpTransport {
    /// HTTP client
    client: Client,
    /// Dedicated client for the long-lived SSE event stream so it does not
    /// contend with regular JSON-RPC POST requests on the same session.
    event_stream_client: Client,
    /// Server URL
    server_url: String,
    /// Request ID counter
    next_id: Arc<Mutex<i64>>,
    /// MCP Streamable HTTP session id (if provided by server)
    session_id: Arc<Mutex<Option<String>>>,
    /// Negotiated MCP protocol context.
    protocol_context: Box<McpProtocolContext>,
    embedded: bool,
    /// Validated custom HTTP header mappings keyed by tool name.
    tool_headers: Arc<Mutex<HashMap<String, Vec<ToolHeaderMapping>>>>,
    /// Whether the tool catalog has been loaded for custom header mappings.
    tool_catalog_loaded: Arc<Mutex<bool>>,
    /// Authentication profile
    auth_profile: Arc<Mutex<Option<Profile>>>,
    /// Host-owned credentials used by embedded callers; never persisted by UXC.
    managed_credentials: Option<ManagedCredentials>,
    /// Injectable authentication behaviour (refresh + persistence).
    auth_handle: Arc<dyn HttpAuthHandle>,
    /// Lock for OAuth refresh operations
    oauth_refresh_lock: Arc<Mutex<()>>,
    /// Buffered server notifications received from the optional SSE GET stream.
    notifications: Arc<Mutex<VecDeque<JsonRpcNotification>>>,
    /// Background reader for the SSE GET stream used by server-to-client notifications.
    event_stream_task: Arc<Mutex<Option<JoinHandle<()>>>>,
    /// Terminal error from the current event stream reader, if any.
    event_stream_error: Arc<Mutex<Option<String>>>,
    /// Open `events/stream` push subscriptions, routed by subscription id.
    stream_router: Arc<StreamRouter>,
    /// JSON-RPC id of the active modern subscriptions/listen request.
    subscription_id: Arc<Mutex<Option<RequestId>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolHeaderMapping {
    header_name: HeaderName,
    path: Vec<String>,
    value_type: ToolHeaderValueType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolHeaderValueType {
    String,
    Integer,
    Boolean,
}

#[derive(Debug)]
pub struct LegacySseTransport {
    client: Client,
    connect_url: String,
    next_id: Arc<Mutex<i64>>,
    auth_profile: Arc<Mutex<Option<Profile>>>,
    /// Injectable authentication behaviour (refresh + persistence).
    auth_handle: Arc<dyn HttpAuthHandle>,
    oauth_refresh_lock: Arc<Mutex<()>>,
    connect_lock: Arc<Mutex<()>>,
    session: Arc<Mutex<Option<LegacySseSession>>>,
    notifications: Arc<Mutex<VecDeque<JsonRpcNotification>>>,
    event_stream_error: Arc<Mutex<Option<String>>>,
    response_timeout: Duration,
}

#[derive(Debug)]
struct LegacySseSession {
    messages_url: String,
    pending: PendingResponses,
    reader_task: JoinHandle<()>,
}

#[derive(Debug)]
pub enum McpRemoteTransport {
    Streamable(McpHttpTransport),
    Legacy(LegacySseTransport),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SseEvent {
    event_type: String,
    data: String,
}

impl McpHttpTransport {
    /// Create a new HTTP transport connected to the given URL
    pub fn new(url: String) -> Result<Self> {
        Self::with_auth_and_timeout(url, None, std::time::Duration::from_secs(30))
    }

    /// Create a new HTTP transport with authentication
    pub fn with_auth(url: String, auth_profile: Option<Profile>) -> Result<Self> {
        Self::with_auth_and_timeout(url, auth_profile, std::time::Duration::from_secs(30))
    }

    pub fn with_auth_and_timeout(
        url: String,
        auth_profile: Option<Profile>,
        request_timeout: Duration,
    ) -> Result<Self> {
        Self::with_auth_timeout_and_era(url, auth_profile, request_timeout, McpProtocolEra::Legacy)
    }

    /// Create a new HTTP transport with an injected auth behaviour handle.
    pub fn with_auth_handle(
        url: String,
        auth_profile: Option<Profile>,
        request_timeout: Duration,
        auth_handle: Arc<dyn HttpAuthHandle>,
    ) -> Result<Self> {
        Self::with_auth_handle_and_era(
            url,
            auth_profile,
            request_timeout,
            auth_handle,
            McpProtocolEra::Legacy,
        )
    }

    /// Create a new HTTP transport with an injected handle and protocol era.
    pub fn with_auth_handle_and_era(
        url: String,
        auth_profile: Option<Profile>,
        request_timeout: Duration,
        auth_handle: Arc<dyn HttpAuthHandle>,
        era: McpProtocolEra,
    ) -> Result<Self> {
        let mut transport =
            Self::with_auth_timeout_and_era(url, auth_profile, request_timeout, era)?;
        transport.auth_handle = auth_handle;
        Ok(transport)
    }

    fn with_auth_timeout_and_era(
        url: String,
        auth_profile: Option<Profile>,
        request_timeout: Duration,
        era: McpProtocolEra,
    ) -> Result<Self> {
        // Validate URL
        let parsed = url::Url::parse(&url).context("Invalid MCP server URL")?;

        // Ensure it's http or https
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            bail!(
                "MCP HTTP transport only supports http:// and https:// URLs, got: {}",
                parsed.scheme()
            );
        }

        let client = build_resilient_http_client(request_timeout, "MCP HTTP transport")?;
        let event_stream_client = build_resilient_http_client(
            std::time::Duration::from_secs(LEGACY_SSE_STREAM_TIMEOUT_SECS),
            "MCP HTTP event stream",
        )?;

        Ok(Self {
            client,
            event_stream_client,
            server_url: url,
            next_id: Arc::new(Mutex::new(1i64)),
            session_id: Arc::new(Mutex::new(None)),
            protocol_context: Box::new(McpProtocolContext {
                era,
                version: match era {
                    McpProtocolEra::Modern => MCP_MODERN_PROTOCOL_VERSION,
                    McpProtocolEra::Legacy => MCP_PROTOCOL_VERSION,
                }
                .to_string(),
                client_capabilities: ClientCapabilities::default(),
                server_capabilities: ServerCapabilities::default(),
                client_info: ClientInfo {
                    name: env!("CARGO_PKG_NAME").to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    title: None,
                    description: None,
                    websiteUrl: None,
                    icons: None,
                },
                server_info: None,
            }),
            embedded: false,
            tool_headers: Arc::new(Mutex::new(HashMap::new())),
            tool_catalog_loaded: Arc::new(Mutex::new(false)),
            auth_profile: Arc::new(Mutex::new(auth_profile)),
            managed_credentials: None,
            auth_handle: default_auth_handle(),
            oauth_refresh_lock: Arc::new(Mutex::new(())),
            notifications: Arc::new(Mutex::new(VecDeque::new())),
            event_stream_task: Arc::new(Mutex::new(None)),
            event_stream_error: Arc::new(Mutex::new(None)),
            stream_router: Arc::new(StreamRouter::default()),
            subscription_id: Arc::new(Mutex::new(None)),
        })
    }

    pub fn embedded(url: String, profile: Option<Profile>, timeout: Duration) -> Result<Self> {
        Self::embedded_with_handle(url, profile, timeout, default_auth_handle())
    }

    /// Create an embedded HTTP transport with an injected auth behaviour
    /// handle. Hosts that resolve profiles from their own credential store
    /// (or supply `ManagedCredentials`) pass a handle that performs refresh;
    /// the kernel default never refreshes or persists.
    pub fn embedded_with_handle(
        url: String,
        profile: Option<Profile>,
        timeout: Duration,
        auth_handle: Arc<dyn HttpAuthHandle>,
    ) -> Result<Self> {
        let mut transport = Self::with_auth_handle_and_era(
            url,
            profile,
            timeout,
            auth_handle,
            McpProtocolEra::Modern,
        )?;
        transport.client = Client::builder()
            .timeout(timeout)
            .user_agent(concat!("uxc/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()?;
        transport.embedded = true;
        Ok(transport)
    }

    /// With no transport profile, supply static or live credentials for each
    /// HTTP send. With a transport profile, observe refreshes of that profile.
    pub fn set_managed_credentials(&mut self, credentials: ManagedCredentials) {
        self.managed_credentials = Some(credentials);
    }

    /// Whether a failed Modern `server/discover` probe means the server only
    /// speaks the Legacy protocol. The embedded send path reports a rejected
    /// probe as a bare HTTP status, a JSON-RPC error, or an untrusted envelope
    /// (`McpRemoteFailure`); each form keeps the HTTP status, which is the
    /// fallback evidence. A JSON-RPC error on any other HTTP status is not.
    fn is_legacy_fallback_probe_failure(err: &anyhow::Error) -> bool {
        let fallback_status = |status: u16| matches!(status, 400 | 404 | 405 | 406 | 415 | 501);
        match err.downcast_ref::<TransportFailure>() {
            Some(TransportFailure::Rpc(-32601)) => true,
            Some(TransportFailure::HttpStatus(status)) => fallback_status(status.as_u16()),
            _ => err
                .downcast_ref::<McpRemoteFailure>()
                .and_then(|failure| failure.http_status)
                .is_some_and(fallback_status),
        }
    }

    pub async fn initialize_embedded(&mut self) -> Result<InitializeResult> {
        // Keep the successful handshake instead of allocating a second session.
        match self.initialize().await {
            Ok(result) => return Ok(result),
            Err(err) if !Self::is_legacy_fallback_probe_failure(&err) => return Err(err),
            Err(_) => {}
        }
        self.protocol_context.era = McpProtocolEra::Legacy;
        self.protocol_context.version = MCP_PROTOCOL_VERSION.into();
        let result = self.initialize().await?;
        if !matches!(
            result.protocolVersion.as_str(),
            "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25"
        ) {
            bail!("Unsupported MCP protocol version");
        }
        self.protocol_context
            .version
            .clone_from(&result.protocolVersion);
        self.initialized().await?;
        Ok(result)
    }

    pub async fn close_embedded(&self) -> Result<()> {
        // Every open push subscription ends with the session.
        self.stream_router.disconnect_all();
        let Some(session) = self.session_id.lock().await.take() else {
            return Ok(());
        };
        self.maybe_refresh_auth_token().await?;
        let status = self
            .send_with_managed_auth_retry("DELETE", |url| {
                Ok(self
                    .client
                    .delete(url)
                    .header("Mcp-Session-Id", &session)
                    .header("MCP-Protocol-Version", &self.protocol_context.version))
            })
            .await?
            .status();
        if status.is_success() || matches!(status.as_u16(), 404 | 405) {
            Ok(()) // Already gone, or server opts out of client termination.
        } else {
            Err(TransportFailure::HttpStatus(status).into())
        }
    }

    /// Send a request and wait for response
    pub async fn send_request(&self, method: &str, params: Option<JsonValue>) -> Result<JsonValue> {
        self.send_request_with_custom_headers(method, params, &[])
            .await
    }

    async fn send_request_with_custom_headers(
        &self,
        method: &str,
        params: Option<JsonValue>,
        custom_headers: &[(HeaderName, HeaderValue)],
    ) -> Result<JsonValue> {
        self.send_request_with_custom_headers_and_capabilities(method, params, custom_headers, None)
            .await
    }

    async fn send_request_with_custom_headers_and_capabilities(
        &self,
        method: &str,
        params: Option<JsonValue>,
        custom_headers: &[(HeaderName, HeaderValue)],
        capabilities: Option<&JsonValue>,
    ) -> Result<JsonValue> {
        self.maybe_refresh_auth_token().await?;
        let params = match self.protocol_context.era {
            McpProtocolEra::Modern => Some(
                self.protocol_context
                    .modern_request_params_with_capabilities(params, capabilities)?,
            ),
            McpProtocolEra::Legacy => params,
        };

        // Generate request ID
        let id = {
            let mut next_id = self.next_id.lock().await;
            let id = *next_id;
            *next_id += 1;
            id
        };

        // Build JSON-RPC request
        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            method: method.to_string(),
            params,
            id: RequestId::Number(id),
        };

        if !self.embedded {
            tracing::debug!(
                "Sending MCP HTTP request: {} to {}",
                method,
                self.server_url
            );
        }

        let mut response = self
            .send_jsonrpc_request(&request, custom_headers)
            .await
            .context("Failed to send HTTP request to MCP server")?;

        if !self.embedded
            && response.status() == reqwest::StatusCode::UNAUTHORIZED
            && self.is_refreshable_profile().await
        {
            self.force_refresh_auth_token().await?;
            response = self
                .send_jsonrpc_request(&request, custom_headers)
                .await
                .context("Failed to send HTTP retry request to MCP server")?;
        }

        let status = response.status();
        if self.embedded {
            if matches!(status.as_u16(), 401 | 403) {
                return Err(TransportFailure::HttpStatus(status).into());
            }
            if status == reqwest::StatusCode::NOT_FOUND && self.session_id.lock().await.is_some() {
                return Err(McpRemoteFailure::http(status, true).into());
            }
        }
        let response_session_id = response
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        if self.protocol_context.era == McpProtocolEra::Legacy
            && (!self.embedded || (method == "initialize" && status.is_success()))
        {
            if let Some(session_id) = response_session_id.as_ref() {
                *self.session_id.lock().await = Some(session_id.clone());
            }
        }
        let www_authenticate = response
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let body = Self::read_response_body(&mut response, content_type.as_deref()).await;
        if self.embedded {
            let body = match body {
                Err(_) if !status.is_success() => {
                    return Err(McpRemoteFailure::http(status, false).into());
                }
                other => other?,
            };
            let parsed = Self::parse_jsonrpc_response(content_type.as_deref(), &body);
            if !status.is_success() && parsed.is_err() {
                return Err(TransportFailure::HttpStatus(status).into());
            }
            let reply = parsed?;
            if reply.jsonrpc != "2.0" || reply.id != request.id {
                if !status.is_success() {
                    return Err(McpRemoteFailure::http(status, false).into());
                }
                bail!("Invalid MCP JSON-RPC response envelope");
            }
            if let Some(error) = reply.error {
                // Preserve initialize's existing fallback predicate without
                // deriving any host metadata from adapter error details.
                return Err(anyhow::Error::new(McpRemoteFailure::rpc(
                    error.code,
                    error.data.as_ref(),
                    Some(status),
                ))
                .context(TransportFailure::Rpc(error.code)));
            }
            if !status.is_success() {
                return Err(TransportFailure::HttpStatus(status).into());
            }
            let result = reply
                .result
                .context("MCP server response missing result field")?;
            if self.protocol_context.era == McpProtocolEra::Modern && method == "server/discover" {
                if let Some(session_id) = response_session_id {
                    *self.session_id.lock().await = Some(session_id);
                }
            }
            return Ok(result);
        }
        let body = body.unwrap_or_else(|_| "Unable to read response body".to_string());

        // Check HTTP status
        if !status.is_success() {
            if let Ok(json_response) = Self::parse_jsonrpc_response(content_type.as_deref(), &body)
            {
                if let Some(error) = json_response.error {
                    return Err(structured_error_from_jsonrpc_error(
                        error.code,
                        &error.message,
                        error.data.as_ref(),
                        "EXECUTION_FAILED",
                    )
                    .into());
                }
            }
            return Self::map_http_error(status, &body, www_authenticate.as_deref());
        }

        // Parse JSON or streamable HTTP (SSE) response
        let json_response = Self::parse_jsonrpc_response(content_type.as_deref(), &body)
            .context("Failed to parse MCP server response")?;

        // Check for JSON-RPC error
        if let Some(error) = json_response.error {
            return Err(structured_error_from_jsonrpc_error(
                error.code,
                &error.message,
                error.data.as_ref(),
                "EXECUTION_FAILED",
            )
            .into());
        }

        // Return result
        let result = json_response
            .result
            .context("MCP server response missing result field")?;
        if self.protocol_context.era == McpProtocolEra::Modern && method == "server/discover" {
            if let Some(session_id) = response_session_id {
                *self.session_id.lock().await = Some(session_id);
            }
        }
        Ok(result)
    }

    async fn send_jsonrpc_request(
        &self,
        request: &JsonRpcRequest,
        custom_headers: &[(HeaderName, HeaderValue)],
    ) -> Result<reqwest::Response> {
        let session_id = self.session_id.lock().await.clone();
        self.send_with_managed_auth_retry("POST", |url| {
            let mut req = self
                .client
                .post(url)
                .header("Content-Type", "application/json")
                .header("Accept", "application/json, text/event-stream");
            if let Some(session_id) = &session_id {
                req = req.header("mcp-session-id", session_id);
            }
            if self.protocol_context.era == McpProtocolEra::Modern {
                req = req
                    .header("MCP-Protocol-Version", &self.protocol_context.version)
                    .header("Mcp-Method", &request.method);
                if let Some(name) = Self::request_name(request)? {
                    req = req.header("Mcp-Name", Self::encode_header_value(name)?);
                }
                for (name, value) in custom_headers {
                    req = req.header(name, value);
                }
            } else if self.embedded && request.method != "initialize" {
                req = req.header("MCP-Protocol-Version", &self.protocol_context.version);
            }
            Ok(req.json(request))
        })
        .await
    }

    fn request_name(request: &JsonRpcRequest) -> Result<Option<&str>> {
        let key = match request.method.as_str() {
            "tools/call" | "prompts/get" | "events/poll" | "events/stream" | "events/resolve" => {
                "name"
            }
            "resources/read" => "uri",
            _ => return Ok(None),
        };
        let value = request
            .params
            .as_ref()
            .and_then(|params| params.get(key))
            .and_then(JsonValue::as_str)
            .with_context(|| {
                format!(
                    "MCP {} request params.{} must be a string",
                    request.method, key
                )
            })?;
        Ok(Some(value))
    }

    fn encode_header_value(value: &str) -> Result<HeaderValue> {
        let plain_safe = !(value.is_empty()
            || (value.starts_with("=?base64?") && value.ends_with("?=")))
            && value.trim_matches([' ', '\t']) == value
            && value
                .bytes()
                .all(|byte| byte == b'\t' || (0x20..=0x7e).contains(&byte));
        let encoded = if plain_safe {
            value.to_string()
        } else {
            format!(
                "=?base64?{}?=",
                base64::engine::general_purpose::STANDARD.encode(value.as_bytes())
            )
        };
        HeaderValue::from_str(&encoded).context("Failed to construct safe MCP HTTP header value")
    }

    async fn is_refreshable_profile(&self) -> bool {
        self.auth_handle
            .supports_refresh_retry(self.auth_profile.lock().await.as_ref())
    }

    async fn notify_managed_refresh(&self, profile: &Profile) -> Result<()> {
        let Some(credentials) = self.managed_credentials.as_ref() else {
            return Ok(());
        };
        let Some(provider) = credentials.provider() else {
            return Ok(());
        };
        let mut refreshed = credentials.clone();
        refreshed.token = Some(profile.api_key.clone());
        provider
            .on_refresh(&refreshed)
            .await
            .map_err(|err| anyhow::anyhow!(err.to_string()))
    }

    async fn maybe_refresh_auth_token(&self) -> Result<()> {
        let mut profile = self.auth_profile.lock().await.clone();
        if let Some(active) = profile.as_mut() {
            let refreshed = self
                .auth_handle
                .refresh_effective_auth_profile(
                    active,
                    &self.client,
                    false,
                    60,
                    Some(&self.server_url),
                )
                .await
                .map_err(|err| self.auth_error(err))?;
            if refreshed {
                if self.managed_credentials.is_some() {
                    self.notify_managed_refresh(active)
                        .await
                        .map_err(|err| self.auth_error(err))?;
                } else {
                    self.auth_handle
                        .persist_profile_update(active)
                        .await
                        .map_err(|err| self.auth_error(err))?;
                }
                *self.auth_profile.lock().await = Some(active.clone());
            }
        }

        Ok(())
    }

    async fn force_refresh_auth_token(&self) -> Result<()> {
        let _refresh_guard = self.oauth_refresh_lock.lock().await;
        let mut profile = self.auth_profile.lock().await.clone().ok_or_else(|| {
            McpAuthError::OAuthRequired("No authentication profile available".to_string())
        })?;
        self.auth_handle
            .refresh_effective_auth_profile(
                &mut profile,
                &self.client,
                true,
                60,
                Some(&self.server_url),
            )
            .await?;
        if self.managed_credentials.is_some() {
            self.notify_managed_refresh(&profile).await?;
        } else {
            self.auth_handle.persist_profile_update(&profile).await?;
        }
        *self.auth_profile.lock().await = Some(profile);

        Ok(())
    }

    fn effective_request_profile(profile: &Profile) -> Profile {
        if profile.auth_type == AuthType::OAuth {
            if let Some(token) = profile.bearer_token() {
                let mut token_profile = profile.clone();
                token_profile.api_key = token.to_string();
                return token_profile;
            }
        }
        profile.clone()
    }

    fn auth_error(&self, err: anyhow::Error) -> anyhow::Error {
        if self.embedded {
            TransportFailure::Authentication.into()
        } else {
            err
        }
    }

    async fn request_auth(
        &self,
        method: &str,
    ) -> Result<(
        crate::profile::ResolvedRequestAuth,
        Option<ManagedCredentials>,
    )> {
        let profile = self.auth_profile.lock().await.clone();
        let (profile, snapshot) = match (profile, &self.managed_credentials) {
            (None, Some(configured)) => match configured.provider() {
                Some(provider) => {
                    let current = provider
                        .credentials()
                        .await
                        .map_err(|err| self.auth_error(err.into()))?;
                    if !managed_credentials_are_usable(&current) {
                        return Err(TransportFailure::Authentication.into());
                    }
                    (Some(profile_from_managed(&current)), Some(current))
                }
                None => {
                    if !managed_credentials_are_usable(configured) {
                        return Err(TransportFailure::Authentication.into());
                    }
                    (Some(profile_from_managed(configured)), None)
                }
            },
            (profile, _) => (profile, None),
        };
        let resolved = Self::resolve_request_auth(method, &self.server_url, profile.as_ref())
            .map_err(|err| self.auth_error(err))?;
        Ok((resolved, snapshot))
    }

    async fn send_with_managed_auth_retry(
        &self,
        method: &str,
        build: impl Fn(&str) -> Result<reqwest::RequestBuilder>,
    ) -> Result<reqwest::Response> {
        let (resolved, snapshot) = self.request_auth(method).await?;
        let response = Self::apply_resolved_request_auth(build(&resolved.url)?, &resolved)
            .send()
            .await?;
        if response.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        let (Some(rejected), Some(provider)) = (
            snapshot,
            self.managed_credentials
                .as_ref()
                .and_then(ManagedCredentials::provider),
        ) else {
            return Ok(response);
        };
        let Ok(Some(refreshed)) = provider.refresh_after_unauthorized(&rejected).await else {
            return Ok(response);
        };
        if !managed_credentials_are_usable(&refreshed) {
            return Ok(response);
        }
        let profile = profile_from_managed(&refreshed);
        let Ok(next) = Self::resolve_request_auth(method, &self.server_url, Some(&profile)) else {
            return Ok(response);
        };
        if !next.has_replacement_headers(&resolved) {
            return Ok(response);
        }
        // Use the hook's snapshot for this single retry; do not re-read the
        // provider or re-enter the retry path.
        Self::apply_resolved_request_auth(build(&next.url)?, &next)
            .send()
            .await
            .map_err(Into::into)
    }

    fn resolve_request_auth(
        method: &str,
        url: &str,
        profile: Option<&Profile>,
    ) -> Result<crate::profile::ResolvedRequestAuth> {
        match profile {
            Some(profile) => {
                let profile = Self::effective_request_profile(profile);
                crate::profile::resolve_profile_request_auth_with_context(
                    &crate::profile::AuthRequestContext::new(method, url),
                    &profile,
                )
            }
            None => Ok(crate::profile::ResolvedRequestAuth {
                url: url.to_string(),
                headers: Vec::new(),
            }),
        }
    }

    fn apply_resolved_request_auth(
        mut req: reqwest::RequestBuilder,
        resolved: &crate::profile::ResolvedRequestAuth,
    ) -> reqwest::RequestBuilder {
        for (name, value) in &resolved.headers {
            req = req.header(name, value);
        }
        req
    }

    fn map_http_error(
        status: reqwest::StatusCode,
        body: &str,
        www_authenticate: Option<&str>,
    ) -> Result<JsonValue> {
        // Only treat 401 as OAuth-required when the server explicitly advertises
        // OAuth-related metadata in the WWW-Authenticate header. Otherwise, fall
        // back to a generic HTTP/auth failure to avoid misleading users of
        // non-OAuth authentication schemes.
        if status == reqwest::StatusCode::UNAUTHORIZED {
            if let Some(header) = www_authenticate {
                if let Some(resource_metadata) =
                    parse_resource_metadata_from_www_authenticate(header)
                {
                    let next_step = format!(
                        "OAuth required.\n\
                         \n\
                         For agents:\n\
                           1. uxc auth oauth start <credential_id> --endpoint <mcp_url> --redirect-uri <callback_uri>\n\
                           2. uxc auth oauth complete <credential_id> --session-id <session_id> --authorization-response '<callback_url_or_code>'\n\
                         \n\
                         Interactive fallback:\n\
                           uxc auth oauth login <credential_id> --endpoint <mcp_url> --client-id <client_id>\n\
                         \n\
                         (resource_metadata: {})",
                        resource_metadata
                    );
                    return Err(McpAuthError::OAuthRequired(next_step).into());
                }
            }
        }

        if status == reqwest::StatusCode::FORBIDDEN {
            return Err(McpAuthError::OAuthScopeInsufficient(format!(
                "MCP server returned HTTP error: {} - {}",
                status, body
            ))
            .into());
        }

        bail!("MCP server returned HTTP error: {} - {}", status, body)
    }

    fn parse_jsonrpc_response(content_type: Option<&str>, body: &str) -> Result<JsonRpcResponse> {
        let content_type = content_type.unwrap_or_default().to_ascii_lowercase();

        if content_type.contains("text/event-stream") {
            return Self::parse_sse_response(body);
        }

        serde_json::from_str::<JsonRpcResponse>(body)
            .or_else(|_| Self::parse_sse_response(body))
            .context("Response is neither JSON-RPC JSON nor JSON-RPC SSE")
    }

    fn parse_sse_response(body: &str) -> Result<JsonRpcResponse> {
        for line in body.lines() {
            let trimmed = line.trim();
            if let Some(data) = trimmed.strip_prefix("data:") {
                let payload = data.trim();
                if payload.is_empty() || payload == "[DONE]" {
                    continue;
                }

                if let Ok(response) = serde_json::from_str::<JsonRpcResponse>(payload) {
                    return Ok(response);
                }
            }
        }

        bail!("No JSON-RPC payload found in SSE response")
    }

    async fn read_response_body(
        response: &mut reqwest::Response,
        content_type: Option<&str>,
    ) -> Result<String> {
        let is_sse = content_type
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains("text/event-stream");

        let mut body = String::new();
        loop {
            let chunk = response
                .chunk()
                .await
                .context("Failed to read SSE response body chunk")?;
            let Some(chunk) = chunk else {
                break;
            };

            body.push_str(&String::from_utf8_lossy(&chunk));
            if is_sse && Self::parse_sse_response(&body).is_ok() {
                break;
            }
            if body.len() >= MAX_STREAM_BODY_BYTES {
                break;
            }
        }

        Ok(body)
    }

    async fn push_notification(
        notifications: &Arc<Mutex<VecDeque<JsonRpcNotification>>>,
        notification: JsonRpcNotification,
    ) {
        let mut queue = notifications.lock().await;
        if queue.len() >= MAX_BUFFERED_NOTIFICATIONS {
            if let Some(dropped) = queue.pop_front() {
                tracing::warn!(
                    method = %dropped.method,
                    max_buffered = MAX_BUFFERED_NOTIFICATIONS,
                    "Dropping oldest buffered MCP HTTP notification"
                );
            }
        }
        queue.push_back(notification);
    }

    async fn set_stream_error(stream_error: &Arc<Mutex<Option<String>>>, message: String) {
        let mut guard = stream_error.lock().await;
        *guard = Some(message);
    }

    fn parse_notification_payload(payload: &str) -> Result<Vec<JsonRpcNotification>> {
        let value = serde_json::from_str::<JsonValue>(payload)
            .with_context(|| format!("Invalid JSON-RPC notification payload: {}", payload))?;
        Self::notifications_from_json(&value)
    }

    fn notifications_from_json(value: &JsonValue) -> Result<Vec<JsonRpcNotification>> {
        match value {
            JsonValue::Array(items) => {
                let mut notifications = Vec::with_capacity(items.len());
                for item in items {
                    notifications.extend(Self::notifications_from_json(item)?);
                }
                Ok(notifications)
            }
            JsonValue::Object(map) if map.contains_key("method") && !map.contains_key("id") => {
                Ok(vec![serde_json::from_value(value.clone())
                    .context("Failed to parse JSON-RPC notification")?])
            }
            JsonValue::Object(_) => Ok(Vec::new()),
            _ => bail!("JSON-RPC notification payload must be an object or array"),
        }
    }

    async fn run_streamable_event_reader(
        mut response: reqwest::Response,
        notifications: Arc<Mutex<VecDeque<JsonRpcNotification>>>,
        stream_error: Arc<Mutex<Option<String>>>,
    ) {
        let mut buffer = String::new();

        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    let chunk_str = String::from_utf8_lossy(&chunk);
                    if buffer.len() + chunk_str.len() > MAX_STREAM_BODY_BYTES {
                        Self::set_stream_error(
                            &stream_error,
                            format!(
                                "MCP HTTP event stream exceeded maximum buffered size of {} bytes",
                                MAX_STREAM_BODY_BYTES
                            ),
                        )
                        .await;
                        return;
                    }
                    buffer.push_str(&chunk_str);
                    match LegacySseTransport::drain_sse_events(&mut buffer) {
                        Ok(events) => {
                            for event in events {
                                if event.event_type != "message" {
                                    continue;
                                }
                                match Self::parse_notification_payload(&event.data) {
                                    Ok(parsed) => {
                                        for notification in parsed {
                                            Self::push_notification(&notifications, notification)
                                                .await;
                                        }
                                    }
                                    Err(err) => {
                                        Self::set_stream_error(
                                            &stream_error,
                                            format!(
                                                "Failed to parse MCP HTTP event notification: {}",
                                                err
                                            ),
                                        )
                                        .await;
                                        return;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            Self::set_stream_error(
                                &stream_error,
                                format!("Failed to parse MCP HTTP event stream: {}", err),
                            )
                            .await;
                            return;
                        }
                    }
                }
                Ok(None) => {
                    Self::set_stream_error(
                        &stream_error,
                        "MCP HTTP event stream closed".to_string(),
                    )
                    .await;
                    return;
                }
                Err(err) => {
                    Self::set_stream_error(
                        &stream_error,
                        format!("Failed to read MCP HTTP event stream chunk: {}", err),
                    )
                    .await;
                    return;
                }
            }
        }
    }

    /// Read the SSE response of an `events/stream` POST. Events
    /// notifications are routed by subscription id to whichever open stream
    /// owns them, so a frame carried by the wrong response still reaches its
    /// own subscription and an unknown id is dropped. Other notifications go
    /// to the shared queue. The reader stops once a
    /// `notifications/events/terminated` ends its own subscription, when the
    /// final JSON-RPC response frame arrives, or when the response body
    /// closes.
    async fn run_event_stream_reader(
        mut response: reqwest::Response,
        request_id: RequestId,
        router: Arc<StreamRouter>,
        notifications: Arc<Mutex<VecDeque<JsonRpcNotification>>>,
    ) {
        let mut buffer = String::new();
        'read: loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    let chunk_str = String::from_utf8_lossy(&chunk);
                    if buffer.len() + chunk_str.len() > MAX_STREAM_BODY_BYTES {
                        break 'read;
                    }
                    buffer.push_str(&chunk_str);
                    let events = match LegacySseTransport::drain_sse_events(&mut buffer) {
                        Ok(events) => events,
                        Err(_) => break 'read,
                    };
                    for event in events {
                        if event.event_type != "message" {
                            continue;
                        }
                        let Ok(value) = serde_json::from_str::<JsonValue>(&event.data) else {
                            break 'read;
                        };
                        if value.get("method").is_some() {
                            let Ok(notification) =
                                serde_json::from_value::<JsonRpcNotification>(value)
                            else {
                                break 'read;
                            };
                            match router.route_notification(&notification) {
                                NotificationDisposition::Unrelated => {
                                    Self::push_notification(&notifications, notification).await;
                                }
                                // The server ended this response's own
                                // subscription. Nothing else is routed to it,
                                // so stop reading instead of waiting for a
                                // final response the server may never send.
                                NotificationDisposition::Terminated(ended)
                                    if ended == request_id =>
                                {
                                    return;
                                }
                                _ => {}
                            }
                        } else if value.get("id").is_some() {
                            let Ok(parsed) = serde_json::from_value::<JsonRpcResponse>(value)
                            else {
                                break 'read;
                            };
                            if parsed.id == request_id {
                                router.finish(&request_id, StreamEnd::Response(parsed));
                                return;
                            }
                        }
                    }
                }
                Ok(None) => break 'read,
                Err(_) => break 'read,
            }
        }
        // The response ended without a final `events/stream` result.
        router.finish(&request_id, StreamEnd::Disconnected);
    }

    fn summarize_body(body: &str) -> String {
        const MAX_CHARS: usize = 240;
        let compact = body.split_whitespace().collect::<Vec<_>>().join(" ");
        if compact.chars().count() <= MAX_CHARS {
            compact
        } else {
            let truncated: String = compact.chars().take(MAX_CHARS).collect();
            format!("{}...", truncated)
        }
    }

    /// Lightweight MCP HTTP probe used for endpoint discovery.
    pub async fn probe_initialize_with_reason(
        url: &str,
        auth_profile: Option<Profile>,
    ) -> Result<ProbeInitializeOutcome> {
        Self::probe_initialize_with_reason_with_handle(url, auth_profile, default_auth_handle())
            .await
    }

    /// Lightweight MCP HTTP probe with a host-injected auth handle.
    pub async fn probe_initialize_with_reason_with_handle(
        url: &str,
        auth_profile: Option<Profile>,
        auth_handle: Arc<dyn HttpAuthHandle>,
    ) -> Result<ProbeInitializeOutcome> {
        let client = build_resilient_http_client(
            std::time::Duration::from_secs(PROBE_TIMEOUT_SECS),
            "MCP HTTP probe",
        )?;

        let modern_context = McpProtocolContext {
            era: McpProtocolEra::Modern,
            version: MCP_MODERN_PROTOCOL_VERSION.to_string(),
            client_capabilities: ClientCapabilities::default(),
            server_capabilities: ServerCapabilities::default(),
            client_info: ClientInfo {
                name: "uxc-probe".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                title: None,
                description: None,
                websiteUrl: None,
                icons: None,
            },
            server_info: None,
        };
        let modern_request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            method: "server/discover".to_string(),
            params: Some(modern_context.modern_request_params(None)?),
            id: RequestId::Number(1),
        };
        let legacy_request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            method: "initialize".to_string(),
            params: Some(serde_json::json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {
                    "name": "uxc-probe",
                    "version": env!("CARGO_PKG_VERSION")
                }
            })),
            id: RequestId::Number(1),
        };

        let mut auth_profile = auth_profile;

        match Self::probe_modern_once(url, &client, &modern_request, auth_profile.as_ref()).await {
            ProbeAttemptResult::Success(mode) => {
                return Ok(ProbeInitializeOutcome::Success(mode));
            }
            ProbeAttemptResult::Unauthorized(reason) => {
                if !auth_handle.supports_refresh_retry(auth_profile.as_ref()) {
                    return Ok(ProbeInitializeOutcome::NotMcp(reason));
                }
                let profile = auth_profile
                    .as_mut()
                    .expect("oauth probe path requires auth profile");
                if let Err(err) = auth_handle
                    .refresh_effective_auth_profile(profile, &client, true, 60, Some(url))
                    .await
                {
                    return Ok(Self::probe_auth_failure_from_refresh_error(err));
                }
                if let Err(err) = auth_handle.persist_profile_update(profile).await {
                    return Ok(ProbeInitializeOutcome::AuthFailed(ProbeAuthFailure {
                        code: ProbeAuthFailureCode::OAuthRefreshFailed,
                        message: format!("Failed to persist refreshed OAuth profile: {}", err),
                    }));
                }
                match Self::probe_modern_once(url, &client, &modern_request, Some(profile)).await {
                    ProbeAttemptResult::Success(mode) => {
                        return Ok(ProbeInitializeOutcome::Success(mode));
                    }
                    ProbeAttemptResult::Unauthorized(retry_reason) => {
                        return Ok(ProbeInitializeOutcome::AuthFailed(ProbeAuthFailure {
                            code: ProbeAuthFailureCode::OAuthRequired,
                            message: format!(
                                "OAuth token rejected after refresh during MCP probe: {}",
                                retry_reason
                            ),
                        }));
                    }
                    ProbeAttemptResult::LegacyBootstrapRequired(_)
                    | ProbeAttemptResult::NotMcp(_) => {}
                }
            }
            ProbeAttemptResult::LegacyBootstrapRequired(_) | ProbeAttemptResult::NotMcp(_) => {}
        }

        match Self::probe_initialize_once(url, &client, &legacy_request, auth_profile.as_ref())
            .await
        {
            ProbeAttemptResult::Success(mode) => Ok(ProbeInitializeOutcome::Success(mode)),
            ProbeAttemptResult::LegacyBootstrapRequired(reason) => {
                Self::probe_legacy_sse_with_oauth_retry(
                    url,
                    &client,
                    &mut auth_profile,
                    reason,
                    &auth_handle,
                )
                .await
            }
            ProbeAttemptResult::Unauthorized(reason) => {
                let is_oauth = auth_handle.supports_refresh_retry(auth_profile.as_ref());

                if !is_oauth {
                    return Ok(ProbeInitializeOutcome::NotMcp(reason));
                }

                // Safe to expect: when `is_oauth` is true, `auth_profile` must be `Some`.
                let profile = auth_profile
                    .as_mut()
                    .expect("oauth probe path requires auth profile");

                if let Err(err) = auth_handle
                    .refresh_effective_auth_profile(profile, &client, true, 60, Some(url))
                    .await
                {
                    return Ok(Self::probe_auth_failure_from_refresh_error(err));
                }

                if let Err(err) = auth_handle.persist_profile_update(profile).await {
                    return Ok(ProbeInitializeOutcome::AuthFailed(ProbeAuthFailure {
                        code: ProbeAuthFailureCode::OAuthRefreshFailed,
                        message: format!("Failed to persist refreshed OAuth profile: {}", err),
                    }));
                }

                match Self::probe_initialize_once(url, &client, &legacy_request, Some(profile))
                    .await
                {
                    ProbeAttemptResult::Success(mode) => Ok(ProbeInitializeOutcome::Success(mode)),
                    ProbeAttemptResult::LegacyBootstrapRequired(reason) => {
                        Self::probe_legacy_sse_with_oauth_retry(
                            url,
                            &client,
                            &mut auth_profile,
                            reason,
                            &auth_handle,
                        )
                        .await
                    }
                    ProbeAttemptResult::Unauthorized(retry_reason) => {
                        Ok(ProbeInitializeOutcome::AuthFailed(ProbeAuthFailure {
                            code: ProbeAuthFailureCode::OAuthRequired,
                            message: format!(
                                "OAuth token rejected after refresh during MCP probe: {}",
                                retry_reason
                            ),
                        }))
                    }
                    ProbeAttemptResult::NotMcp(reason) => {
                        Ok(ProbeInitializeOutcome::NotMcp(reason))
                    }
                }
            }
            ProbeAttemptResult::NotMcp(reason) => Ok(ProbeInitializeOutcome::NotMcp(reason)),
        }
    }

    async fn probe_modern_once(
        url: &str,
        client: &Client,
        request: &JsonRpcRequest,
        auth_profile: Option<&Profile>,
    ) -> ProbeAttemptResult {
        let resolved = match Self::resolve_request_auth("POST", url, auth_profile) {
            Ok(resolved) => resolved,
            Err(err) => {
                return ProbeAttemptResult::NotMcp(format!(
                    "failed to apply auth profile to url: {}",
                    err
                ));
            }
        };
        let req = client
            .post(&resolved.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", MCP_MODERN_PROTOCOL_VERSION)
            .header("Mcp-Method", &request.method);
        let req = Self::apply_resolved_request_auth(req, &resolved);
        let mut response = match req.json(request).send().await {
            Ok(response) => response,
            Err(err) => {
                return ProbeAttemptResult::NotMcp(format!("request failed: {}", err));
            }
        };
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            let body = response.text().await.unwrap_or_default();
            return ProbeAttemptResult::Unauthorized(format!(
                "HTTP {}: {}",
                status,
                Self::summarize_body(&body)
            ));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let body = match Self::read_response_body(&mut response, content_type.as_deref()).await {
            Ok(body) => body,
            Err(err) => {
                return ProbeAttemptResult::NotMcp(format!(
                    "failed to read response body: {}",
                    err
                ));
            }
        };
        let parsed = Self::parse_jsonrpc_response(content_type.as_deref(), &body);
        if let Ok(response) = parsed {
            if let Some(error) = response.error {
                let recognized_modern = matches!(error.code, -32022..=-32020)
                    || (error.code == -32601 && status == reqwest::StatusCode::NOT_FOUND);
                if recognized_modern {
                    return ProbeAttemptResult::Success(McpHttpMode::ModernStreamableHttp);
                }
                return ProbeAttemptResult::LegacyBootstrapRequired(format!(
                    "JSON-RPC error {}: {}",
                    error.code, error.message
                ));
            }
            if let Some(result) = response.result {
                return match serde_json::from_value::<DiscoverResult>(result) {
                    Ok(_) => ProbeAttemptResult::Success(McpHttpMode::ModernStreamableHttp),
                    Err(err) => ProbeAttemptResult::LegacyBootstrapRequired(format!(
                        "invalid server/discover result: {}",
                        err
                    )),
                };
            }
        }
        let reason = format!("HTTP {}: {}", status, Self::summarize_body(&body));
        if matches!(
            status,
            reqwest::StatusCode::BAD_REQUEST
                | reqwest::StatusCode::NOT_FOUND
                | reqwest::StatusCode::METHOD_NOT_ALLOWED
        ) {
            ProbeAttemptResult::LegacyBootstrapRequired(reason)
        } else {
            ProbeAttemptResult::NotMcp(reason)
        }
    }

    async fn probe_legacy_sse_with_oauth_retry(
        url: &str,
        client: &Client,
        auth_profile: &mut Option<Profile>,
        probe_reason: String,
        auth_handle: &Arc<dyn HttpAuthHandle>,
    ) -> Result<ProbeInitializeOutcome> {
        match Self::probe_legacy_sse_once(url, client, auth_profile.as_ref()).await {
            ProbeAttemptResult::Success(mode) => Ok(ProbeInitializeOutcome::Success(mode)),
            ProbeAttemptResult::Unauthorized(reason) => {
                let is_oauth = auth_handle.supports_refresh_retry(auth_profile.as_ref());

                if !is_oauth {
                    return Ok(ProbeInitializeOutcome::NotMcp(format!(
                        "{}; {}",
                        probe_reason, reason
                    )));
                }

                let profile = auth_profile
                    .as_mut()
                    .expect("oauth probe path requires auth profile");

                if let Err(err) = auth_handle
                    .refresh_effective_auth_profile(profile, client, true, 60, Some(url))
                    .await
                {
                    return Ok(Self::probe_auth_failure_from_refresh_error(err));
                }

                if let Err(err) = auth_handle.persist_profile_update(profile).await {
                    return Ok(ProbeInitializeOutcome::AuthFailed(ProbeAuthFailure {
                        code: ProbeAuthFailureCode::OAuthRefreshFailed,
                        message: format!("Failed to persist refreshed OAuth profile: {}", err),
                    }));
                }

                match Self::probe_legacy_sse_once(url, client, Some(profile)).await {
                    ProbeAttemptResult::Success(mode) => Ok(ProbeInitializeOutcome::Success(mode)),
                    ProbeAttemptResult::Unauthorized(retry_reason) => {
                        Ok(ProbeInitializeOutcome::AuthFailed(ProbeAuthFailure {
                            code: ProbeAuthFailureCode::OAuthRequired,
                            message: format!(
                                "OAuth token rejected after refresh during MCP probe: {}",
                                retry_reason
                            ),
                        }))
                    }
                    ProbeAttemptResult::LegacyBootstrapRequired(legacy_reason)
                    | ProbeAttemptResult::NotMcp(legacy_reason) => {
                        Ok(ProbeInitializeOutcome::NotMcp(format!(
                            "{}; {}",
                            probe_reason, legacy_reason
                        )))
                    }
                }
            }
            ProbeAttemptResult::LegacyBootstrapRequired(legacy_reason)
            | ProbeAttemptResult::NotMcp(legacy_reason) => Ok(ProbeInitializeOutcome::NotMcp(
                format!("{}; {}", probe_reason, legacy_reason),
            )),
        }
    }

    async fn probe_initialize_once(
        url: &str,
        client: &Client,
        request: &JsonRpcRequest,
        auth_profile: Option<&Profile>,
    ) -> ProbeAttemptResult {
        let resolved = match Self::resolve_request_auth("POST", url, auth_profile) {
            Ok(resolved) => resolved,
            Err(err) => {
                return ProbeAttemptResult::NotMcp(format!(
                    "failed to apply auth profile to url: {}",
                    err
                ));
            }
        };
        let req = client
            .post(&resolved.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        let req = Self::apply_resolved_request_auth(req, &resolved);
        let mut response = match req.json(request).send().await {
            Ok(response) => response,
            Err(err) => {
                return ProbeAttemptResult::NotMcp(format!("request failed: {}", err));
            }
        };

        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            let body = response.text().await.unwrap_or_default();
            return ProbeAttemptResult::Unauthorized(format!(
                "HTTP {}: {}",
                status,
                Self::summarize_body(&body)
            ));
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let reason = format!("HTTP {}: {}", status, Self::summarize_body(&body));
            return if status.is_client_error() {
                ProbeAttemptResult::LegacyBootstrapRequired(reason)
            } else {
                ProbeAttemptResult::NotMcp(reason)
            };
        }

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let body = match Self::read_response_body(&mut response, content_type.as_deref()).await {
            Ok(body) => body,
            Err(err) => {
                return ProbeAttemptResult::NotMcp(format!(
                    "failed to read response body: {}",
                    err
                ));
            }
        };

        let response = match Self::parse_jsonrpc_response(content_type.as_deref(), &body) {
            Ok(response) => response,
            Err(err) => {
                return ProbeAttemptResult::NotMcp(format!("invalid JSON-RPC payload: {}", err));
            }
        };

        if let Some(error) = response.error {
            return ProbeAttemptResult::NotMcp(format!(
                "JSON-RPC error {}: {}",
                error.code, error.message
            ));
        }

        let Some(result) = response.result else {
            return ProbeAttemptResult::NotMcp("missing JSON-RPC result field".to_string());
        };

        match serde_json::from_value::<InitializeResult>(result) {
            Ok(_) => ProbeAttemptResult::Success(McpHttpMode::LegacyStreamableHttp),
            Err(err) => ProbeAttemptResult::NotMcp(format!("invalid initialize result: {}", err)),
        }
    }

    async fn probe_legacy_sse_once(
        url: &str,
        client: &Client,
        auth_profile: Option<&Profile>,
    ) -> ProbeAttemptResult {
        let resolved = match Self::resolve_request_auth("GET", url, auth_profile) {
            Ok(resolved) => resolved,
            Err(err) => {
                return ProbeAttemptResult::NotMcp(format!(
                    "failed to apply auth profile to url: {}",
                    err
                ));
            }
        };
        let req = client
            .get(&resolved.url)
            .header("Accept", "text/event-stream");
        let req = Self::apply_resolved_request_auth(req, &resolved);

        let mut response = match req.send().await {
            Ok(response) => response,
            Err(err) => return ProbeAttemptResult::NotMcp(format!("request failed: {}", err)),
        };

        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            let body = response.text().await.unwrap_or_default();
            return ProbeAttemptResult::Unauthorized(format!(
                "HTTP {}: {}",
                status,
                Self::summarize_body(&body)
            ));
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return ProbeAttemptResult::NotMcp(format!(
                "HTTP {}: {}",
                status,
                Self::summarize_body(&body)
            ));
        }

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !content_type.contains("text/event-stream") {
            return ProbeAttemptResult::NotMcp(format!(
                "unexpected content-type for legacy SSE bootstrap: {}",
                content_type
            ));
        }

        let mut buffer = String::new();
        while buffer.len() < MAX_STREAM_BODY_BYTES {
            match response.chunk().await {
                Ok(Some(chunk)) => buffer.push_str(&String::from_utf8_lossy(&chunk)),
                Ok(None) => break,
                Err(err) => {
                    return ProbeAttemptResult::NotMcp(format!(
                        "failed to read legacy SSE bootstrap: {}",
                        err
                    ));
                }
            }

            match LegacySseTransport::drain_sse_events(&mut buffer) {
                Ok(events) => {
                    if events.iter().any(|event| event.event_type == "endpoint") {
                        return ProbeAttemptResult::Success(McpHttpMode::LegacySse);
                    }
                }
                Err(err) => {
                    return ProbeAttemptResult::NotMcp(format!(
                        "invalid legacy SSE event stream: {}",
                        err
                    ));
                }
            }
        }

        ProbeAttemptResult::NotMcp(
            "legacy SSE bootstrap stream did not emit endpoint event".to_string(),
        )
    }

    fn probe_auth_failure_from_refresh_error(err: anyhow::Error) -> ProbeInitializeOutcome {
        let code = err
            .chain()
            .find_map(|cause| cause.downcast_ref::<McpAuthError>())
            .map(|uxc_err| match uxc_err {
                McpAuthError::OAuthRequired(_) => ProbeAuthFailureCode::OAuthRequired,
                McpAuthError::OAuthRefreshFailed(_) => ProbeAuthFailureCode::OAuthRefreshFailed,
                _ => ProbeAuthFailureCode::OAuthRefreshFailed,
            })
            .unwrap_or(ProbeAuthFailureCode::OAuthRefreshFailed);

        ProbeInitializeOutcome::AuthFailed(ProbeAuthFailure {
            code,
            message: format!("OAuth refresh failed during MCP probe: {}", err),
        })
    }

    /// Lightweight MCP HTTP probe used for endpoint discovery.
    pub async fn probe_initialize(url: &str, auth_profile: Option<Profile>) -> Result<bool> {
        Ok(matches!(
            Self::probe_initialize_with_reason(url, auth_profile).await?,
            ProbeInitializeOutcome::Success(_)
        ))
    }

    /// Initialize the MCP session
    pub async fn initialize(&self) -> Result<InitializeResult> {
        if self.protocol_context.era == McpProtocolEra::Modern {
            let result = self.send_request("server/discover", None).await?;
            let discover: DiscoverResult =
                serde_json::from_value(result).context("Failed to parse server/discover result")?;
            if !discover
                .supportedVersions
                .iter()
                .any(|version| version == MCP_MODERN_PROTOCOL_VERSION)
            {
                bail!(
                    "MCP server does not support protocol version {}",
                    MCP_MODERN_PROTOCOL_VERSION
                );
            }
            let server_info = discover.server_info();
            return Ok(InitializeResult {
                protocolVersion: MCP_MODERN_PROTOCOL_VERSION.to_string(),
                capabilities: discover.capabilities,
                serverInfo: server_info,
                instructions: discover.instructions,
            });
        }
        if !self.embedded {
            tracing::info!("Initializing MCP HTTP session with {}", self.server_url);
        }
        let params = serde_json::json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {
                "roots": {
                    "listChanged": true
                }
            },
            "clientInfo": {
                "name": "uxc",
                "version": env!("CARGO_PKG_VERSION")
            }
        });

        let result = self.send_request("initialize", Some(params)).await?;
        serde_json::from_value(result).context("Failed to parse initialize result")
    }

    /// Send the `notifications/initialized` JSON-RPC notification.
    ///
    /// MCP lifecycle (2025-03-26) requires the client to send this notification
    /// after `initialize` returns successfully. Spec-compliant servers will not
    /// service subsequent requests on the session until this ack has been
    /// received. The notification carries no id and expects no response body;
    /// servers typically reply with 202 Accepted or 204 No Content.
    pub async fn initialized(&self) -> Result<()> {
        if self.protocol_context.era == McpProtocolEra::Modern {
            return Ok(());
        }
        self.maybe_refresh_auth_token().await?;

        let notification = JsonRpcNotification {
            jsonrpc: "2.0".to_string(),
            method: "notifications/initialized".to_string(),
            params: None,
        };

        if !self.embedded {
            tracing::debug!(
                "Sending MCP HTTP notification: {} to {}",
                notification.method,
                self.server_url
            );
        }

        let response = self
            .send_jsonrpc_notification(&notification)
            .await
            .context("Failed to send HTTP notification to MCP server")?;

        let status = response.status();
        if !status.is_success() {
            if self.embedded {
                return Err(TransportFailure::HttpStatus(status).into());
            }
            let www_authenticate = response
                .headers()
                .get(reqwest::header::WWW_AUTHENTICATE)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            let body = response.text().await.unwrap_or_default();
            Self::map_http_error(status, &body, www_authenticate.as_deref())?;
            unreachable!("map_http_error should always return an error");
        }

        Ok(())
    }

    /// POST a JSON-RPC notification (no id, no response body) reusing the
    /// session id and resolved auth headers from `send_jsonrpc_request`.
    async fn send_jsonrpc_notification(
        &self,
        notification: &JsonRpcNotification,
    ) -> Result<reqwest::Response> {
        let session_id = self.session_id.lock().await.clone();
        self.send_with_managed_auth_retry("POST", |url| {
            let mut req = self
                .client
                .post(url)
                .header("Content-Type", "application/json")
                .header("Accept", "application/json, text/event-stream");
            if let Some(session_id) = &session_id {
                req = req.header("mcp-session-id", session_id);
            }

            if self.embedded {
                req = req.header("MCP-Protocol-Version", &self.protocol_context.version);
            }
            Ok(req.json(notification))
        })
        .await
    }

    /// List available tools
    pub async fn list_tools(&self) -> Result<Vec<Tool>> {
        Ok(self.list_tools_catalog().await?.items)
    }

    pub async fn list_tools_catalog(&self) -> Result<ToolsCatalog> {
        let mut catalog = self
            .list_catalog::<Tool, ToolsListResponse>("tools/list")
            .await?;
        if self.protocol_context.era == McpProtocolEra::Legacy {
            return Ok(catalog);
        }

        let mut headers_by_tool = HashMap::new();
        let mut valid_tools = Vec::with_capacity(catalog.items.len());
        for tool in catalog.items {
            match Self::tool_header_mappings(&tool) {
                Ok(mappings) => {
                    headers_by_tool.insert(tool.name.clone(), mappings);
                    valid_tools.push(tool);
                }
                Err(err) => {
                    tracing::warn!(
                        tool = %tool.name,
                        reason = %err,
                        "Excluding MCP tool with invalid x-mcp-header annotation"
                    );
                }
            }
        }
        *self.tool_headers.lock().await = headers_by_tool;
        *self.tool_catalog_loaded.lock().await = true;
        catalog.metadata.itemCount = valid_tools.len();
        catalog.items = valid_tools;
        Ok(catalog)
    }

    /// Call a tool
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Option<JsonValue>,
    ) -> Result<ToolCallResult> {
        self.call_tool_with_options(name, arguments, &McpExecutionOptions::default())
            .await
    }

    pub async fn call_tool_with_options(
        &self,
        name: &str,
        arguments: Option<JsonValue>,
        options: &McpExecutionOptions,
    ) -> Result<ToolCallResult> {
        if self.protocol_context.era == McpProtocolEra::Modern
            && !*self.tool_catalog_loaded.lock().await
        {
            let _ = self.list_tools().await?;
        }

        let mut params = serde_json::Map::new();
        params.insert("name".to_string(), JsonValue::String(name.to_string()));
        params.insert(
            "arguments".to_string(),
            arguments.clone().unwrap_or_else(|| serde_json::json!({})),
        );
        if let Some(continuation) = &options.continuation {
            let continuation = continuation
                .as_object()
                .context("MCP continuation must be a JSON object")?;
            for (key, value) in continuation {
                if matches!(key.as_str(), "name" | "arguments" | "_meta") {
                    bail!("MCP continuation must not override '{}'", key);
                }
                params.insert(key.clone(), value.clone());
            }
        }
        let params = JsonValue::Object(params);

        let headers = self
            .custom_tool_headers(name, arguments.as_ref())
            .await
            .with_context(|| format!("Failed to build custom headers for tool '{}'", name))?;
        let result = match self
            .send_request_with_custom_headers_and_capabilities(
                "tools/call",
                Some(params.clone()),
                &headers,
                options.capabilities.as_ref(),
            )
            .await
        {
            Err(err)
                if self.protocol_context.era == McpProtocolEra::Modern
                    && Self::is_header_mismatch(&err) =>
            {
                let _ = self.list_tools().await?;
                let refreshed_headers = self
                    .custom_tool_headers(name, arguments.as_ref())
                    .await
                    .with_context(|| {
                        format!("Failed to rebuild custom headers for tool '{}'", name)
                    })?;
                self.send_request_with_custom_headers_and_capabilities(
                    "tools/call",
                    Some(params),
                    &refreshed_headers,
                    options.capabilities.as_ref(),
                )
                .await?
            }
            result => result?,
        };

        serde_json::from_value(result).context("Failed to parse tools/call result")
    }

    fn is_header_mismatch(err: &anyhow::Error) -> bool {
        structured_error_from_anyhow(err)
            .and_then(|error| error.details)
            .and_then(|details| details.get("jsonrpc_code").and_then(JsonValue::as_i64))
            == Some(-32020)
    }

    pub async fn call_events(
        &self,
        method: &str,
        params: JsonValue,
        capabilities: &JsonValue,
    ) -> Result<JsonValue> {
        let modern = self.protocol_context.era == McpProtocolEra::Modern;
        let headers = if modern && method == "events/poll" {
            self.event_param_headers(&params, capabilities).await?
        } else {
            Vec::new()
        };
        let mut result = self
            .send_request_with_custom_headers_and_capabilities(
                method,
                Some(params),
                &headers,
                Some(capabilities),
            )
            .await?;
        if modern && method == "events/list" {
            if let Some(events) = result.get_mut("events").and_then(JsonValue::as_array_mut) {
                events.retain(|event| {
                    match Self::schema_header_mappings(event.get("inputSchema")) {
                        Ok(_) => true,
                        Err(err) => {
                            tracing::warn!(name = ?event.get("name"), %err, "Skipping MCP event with invalid x-mcp-header annotations");
                            false
                        }
                    }
                });
            }
        }
        Ok(result)
    }

    /// `Mcp-Param-*` headers for an `events/poll` or `events/stream` request,
    /// from the event type's `x-mcp-header` annotations.
    async fn event_param_headers(
        &self,
        params: &JsonValue,
        capabilities: &JsonValue,
    ) -> Result<Vec<(HeaderName, HeaderValue)>> {
        if !params["arguments"]
            .as_object()
            .is_some_and(|obj| !obj.is_empty())
        {
            return Ok(Vec::new());
        }
        let name = params["name"].as_str().context("Missing event name")?;
        let mappings = self.event_header_mappings(name, capabilities).await?;
        Self::argument_headers(mappings, params.get("arguments"))
    }

    // Fetch descriptors only when there are arguments that could require routing
    // headers. Do not persist descriptors across authentication contexts or retry polls.
    async fn event_header_mappings(
        &self,
        name: &str,
        capabilities: &JsonValue,
    ) -> Result<Vec<ToolHeaderMapping>> {
        let mut params = None;
        let mut seen = std::collections::HashSet::new();
        for _ in 0..super::types::MCP_LIST_MAX_PAGES {
            let page = self
                .send_request_with_custom_headers_and_capabilities(
                    "events/list",
                    params,
                    &[],
                    Some(capabilities),
                )
                .await?;
            let events = page["events"]
                .as_array()
                .context("Missing events/list events array")?;
            if let Some(event) = events
                .iter()
                .find(|event| event["name"].as_str() == Some(name))
            {
                return Self::schema_header_mappings(event.get("inputSchema"))
                    .context("Invalid MCP event routing header annotations");
            }
            let Some(cursor) = page["nextCursor"].as_str() else {
                // Let the server return the protocol error for the event name.
                return Ok(Vec::new());
            };
            if !seen.insert(cursor.to_string()) {
                bail!("MCP events/list pagination detected a cursor cycle");
            }
            params = Some(serde_json::json!({"cursor": cursor}));
        }
        bail!("MCP events/list pagination exceeded the maximum page count")
    }

    async fn custom_tool_headers(
        &self,
        name: &str,
        arguments: Option<&JsonValue>,
    ) -> Result<Vec<(HeaderName, HeaderValue)>> {
        if self.protocol_context.era == McpProtocolEra::Legacy {
            return Ok(Vec::new());
        }
        let mappings = self
            .tool_headers
            .lock()
            .await
            .get(name)
            .cloned()
            .unwrap_or_default();
        Self::argument_headers(mappings, arguments)
    }

    fn argument_headers(
        mappings: Vec<ToolHeaderMapping>,
        arguments: Option<&JsonValue>,
    ) -> Result<Vec<(HeaderName, HeaderValue)>> {
        let Some(arguments) = arguments else {
            return Ok(Vec::new());
        };
        let mut headers = Vec::with_capacity(mappings.len());
        for mapping in mappings {
            let Some(value) = Self::value_at_path(arguments, &mapping.path) else {
                continue;
            };
            let value = match mapping.value_type {
                ToolHeaderValueType::String => value
                    .as_str()
                    .context("x-mcp-header string argument must be a string")?
                    .to_string(),
                ToolHeaderValueType::Integer => {
                    let integer = value
                        .as_i64()
                        .context("x-mcp-header integer argument must be an integer")?;
                    const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;
                    if !(-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&integer) {
                        bail!("x-mcp-header integer argument exceeds the safe integer range");
                    }
                    integer.to_string()
                }
                ToolHeaderValueType::Boolean => value
                    .as_bool()
                    .context("x-mcp-header boolean argument must be a boolean")?
                    .to_string(),
            };
            headers.push((mapping.header_name, Self::encode_header_value(&value)?));
        }
        Ok(headers)
    }

    fn value_at_path<'a>(value: &'a JsonValue, path: &[String]) -> Option<&'a JsonValue> {
        path.iter().try_fold(value, |current, key| current.get(key))
    }

    fn tool_header_mappings(tool: &Tool) -> Result<Vec<ToolHeaderMapping>> {
        Self::schema_header_mappings(tool.inputSchema.as_ref())
    }

    fn schema_header_mappings(schema: Option<&JsonValue>) -> Result<Vec<ToolHeaderMapping>> {
        let Some(schema) = schema else {
            return Ok(Vec::new());
        };
        let mut mappings = Vec::new();
        let mut names = std::collections::HashSet::new();
        Self::collect_tool_header_mappings(
            schema,
            &mut Vec::new(),
            true,
            &mut mappings,
            &mut names,
        )?;
        Ok(mappings)
    }

    fn collect_tool_header_mappings(
        schema: &JsonValue,
        path: &mut Vec<String>,
        statically_reachable: bool,
        mappings: &mut Vec<ToolHeaderMapping>,
        names: &mut std::collections::HashSet<String>,
    ) -> Result<()> {
        let Some(object) = schema.as_object() else {
            return Ok(());
        };
        if let Some(annotation) = object.get("x-mcp-header") {
            if !statically_reachable || path.is_empty() {
                bail!("x-mcp-header annotation is not statically reachable via properties");
            }
            let name = annotation
                .as_str()
                .context("x-mcp-header annotation must be a string")?;
            if name.is_empty() {
                bail!("x-mcp-header annotation must not be empty");
            }
            let header_name = HeaderName::from_bytes(format!("Mcp-Param-{}", name).as_bytes())
                .context("x-mcp-header annotation is not a valid HTTP field-name token")?;
            if !names.insert(name.to_ascii_lowercase()) {
                bail!("x-mcp-header annotations must be case-insensitively unique");
            }
            let value_type = match object.get("type").and_then(JsonValue::as_str) {
                Some("string") => ToolHeaderValueType::String,
                Some("integer") => ToolHeaderValueType::Integer,
                Some("boolean") => ToolHeaderValueType::Boolean,
                _ => bail!("x-mcp-header annotation requires string, integer, or boolean type"),
            };
            mappings.push(ToolHeaderMapping {
                header_name,
                path: path.clone(),
                value_type,
            });
        }

        for (keyword, child) in object {
            if keyword == "properties" {
                if let Some(properties) = child.as_object() {
                    for (property, property_schema) in properties {
                        path.push(property.clone());
                        Self::collect_tool_header_mappings(
                            property_schema,
                            path,
                            statically_reachable,
                            mappings,
                            names,
                        )?;
                        path.pop();
                    }
                }
            } else if child.is_object() || child.is_array() {
                Self::find_unreachable_tool_header(child)?;
            }
        }
        Ok(())
    }

    fn find_unreachable_tool_header(value: &JsonValue) -> Result<()> {
        match value {
            JsonValue::Object(object) => {
                if object.contains_key("x-mcp-header") {
                    bail!("x-mcp-header annotation is not statically reachable via properties");
                }
                for child in object.values() {
                    Self::find_unreachable_tool_header(child)?;
                }
            }
            JsonValue::Array(items) => {
                for child in items {
                    Self::find_unreachable_tool_header(child)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// List available resources
    pub async fn list_resources(&self) -> Result<Vec<Resource>> {
        Ok(self.list_resources_catalog().await?.items)
    }

    pub async fn list_resources_catalog(&self) -> Result<ResourcesCatalog> {
        self.list_catalog::<Resource, ResourcesListResponse>("resources/list")
            .await
    }

    /// Read a resource
    pub async fn read_resource(&self, uri: &str) -> Result<ResourceContents> {
        let params = serde_json::json!({
            "uri": uri
        });

        let result = self.send_request("resources/read", Some(params)).await?;

        parse_read_resource_result(result)
    }

    pub async fn subscribe_resource(&self, uri: &str) -> Result<()> {
        if self.protocol_context.era == McpProtocolEra::Modern {
            bail!(
                "MCP resource subscriptions require subscriptions/listen for protocol {}",
                self.protocol_context.version
            );
        }
        let params = serde_json::json!({
            "uri": uri
        });
        let _ = self
            .send_request("resources/subscribe", Some(params))
            .await?;
        Ok(())
    }

    pub async fn unsubscribe_resource(&self, uri: &str) -> Result<()> {
        if self.protocol_context.era == McpProtocolEra::Modern {
            bail!(
                "MCP resource subscriptions require subscriptions/listen for protocol {}",
                self.protocol_context.version
            );
        }
        let params = serde_json::json!({
            "uri": uri
        });
        let _ = self
            .send_request("resources/unsubscribe", Some(params))
            .await?;
        Ok(())
    }

    pub async fn drain_notifications(&self) -> Vec<JsonRpcNotification> {
        let mut queue = self.notifications.lock().await;
        queue.drain(..).collect()
    }

    pub async fn take_stream_error(&self) -> Option<String> {
        self.event_stream_error.lock().await.take()
    }

    /// Events notifications dropped because their subscription id was
    /// missing, unknown or already closed.
    pub fn dropped_event_notifications(&self) -> u64 {
        self.stream_router.dropped_notifications()
    }

    pub async fn shutdown_event_stream(&self) {
        if let Some(task) = self.event_stream_task.lock().await.take() {
            task.abort();
        }
        *self.subscription_id.lock().await = None;
    }

    pub async fn start_subscription(&self, filter: SubscriptionFilter) -> Result<RequestId> {
        if self.protocol_context.era != McpProtocolEra::Modern {
            bail!("subscriptions/listen requires modern MCP");
        }
        if filter.is_empty() {
            bail!("subscriptions/listen requires at least one notification filter");
        }
        self.shutdown_event_stream().await;
        self.maybe_refresh_auth_token().await?;

        let id = {
            let mut next_id = self.next_id.lock().await;
            let id = RequestId::Number(*next_id);
            *next_id += 1;
            id
        };
        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: id.clone(),
            method: "subscriptions/listen".to_string(),
            params: Some(
                self.protocol_context
                    .modern_request_params(Some(json!({ "notifications": filter })))?,
            ),
        };
        let mut response = self.send_jsonrpc_request(&request, &[]).await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED
            && self.is_refreshable_profile().await
        {
            self.force_refresh_auth_token().await?;
            response = self.send_jsonrpc_request(&request, &[]).await?;
        }
        let status = response.status();
        if !status.is_success() {
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Unable to read response body".to_string());
            Self::map_http_error(status, &body, None)?;
            unreachable!("map_http_error should always return an error");
        }
        let is_sse = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"));
        if !is_sse {
            bail!("subscriptions/listen HTTP response must use text/event-stream");
        }

        *self.event_stream_error.lock().await = None;
        *self.subscription_id.lock().await = Some(id.clone());
        let notifications = self.notifications.clone();
        let stream_error = self.event_stream_error.clone();
        *self.event_stream_task.lock().await = Some(tokio::spawn(async move {
            Self::run_streamable_event_reader(response, notifications, stream_error).await;
        }));
        Ok(id)
    }

    /// List available prompts
    pub async fn list_prompts(&self) -> Result<Vec<Prompt>> {
        Ok(self.list_prompts_catalog().await?.items)
    }

    /// Open a long-lived SEP-3415 `events/stream` push subscription.
    ///
    /// The request is sent as a POST and the SSE response stream is read by a
    /// background task. Any number of streams may be open at once; each is
    /// routed by its subscription id and buffered in its own mailbox of
    /// `capacity` frames. The stream ends when the server sends the final
    /// `StreamEventsResult` frame or closes the response.
    pub(crate) async fn start_event_stream(
        &self,
        params: JsonValue,
        capabilities: &JsonValue,
        capacity: usize,
    ) -> Result<RoutedStream> {
        if self.protocol_context.era != McpProtocolEra::Modern {
            bail!("events/stream requires modern MCP");
        }
        self.maybe_refresh_auth_token().await?;
        let headers = self.event_param_headers(&params, capabilities).await?;

        let id = {
            let mut next_id = self.next_id.lock().await;
            let id = RequestId::Number(*next_id);
            *next_id += 1;
            id
        };
        let params = Some(
            self.protocol_context
                .modern_request_params_with_capabilities(Some(params), Some(capabilities))?,
        );
        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: id.clone(),
            method: "events/stream".to_string(),
            params,
        };
        let mut response = self.send_jsonrpc_request(&request, &headers).await?;
        if !self.embedded
            && response.status() == reqwest::StatusCode::UNAUTHORIZED
            && self.is_refreshable_profile().await
        {
            self.force_refresh_auth_token().await?;
            response = self.send_jsonrpc_request(&request, &headers).await?;
        }
        let status = response.status();
        if self.embedded && matches!(status.as_u16(), 401 | 403) {
            return Err(TransportFailure::HttpStatus(status).into());
        }
        if !status.is_success() {
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Unable to read response body".to_string());
            if self.embedded {
                if let Ok(reply) = serde_json::from_str::<JsonRpcResponse>(&body) {
                    if reply.jsonrpc == "2.0" && reply.id == id {
                        if let Some(error) = reply.error {
                            return Err(McpRemoteFailure::rpc(
                                error.code,
                                error.data.as_ref(),
                                Some(status),
                            )
                            .into());
                        }
                    }
                }
                return Err(TransportFailure::HttpStatus(status).into());
            }
            Self::map_http_error(status, &body, None)?;
            unreachable!("map_http_error should always return an error");
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !content_type.contains("text/event-stream") {
            // An invalid subscription answers immediately with a JSON-RPC
            // error body instead of opening a stream.
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "Unable to read response body".to_string());
            if let Ok(parsed) = serde_json::from_str::<JsonRpcResponse>(&body) {
                if self.embedded && (parsed.jsonrpc != "2.0" || parsed.id != id) {
                    bail!("Invalid MCP JSON-RPC response envelope");
                }
                if let Some(error) = parsed.error {
                    if self.embedded {
                        return Err(McpRemoteFailure::rpc(
                            error.code,
                            error.data.as_ref(),
                            Some(status),
                        )
                        .into());
                    }
                    return Err(structured_error_from_jsonrpc_error(
                        error.code,
                        &error.message,
                        error.data.as_ref(),
                        "EXECUTION_FAILED",
                    )
                    .into());
                }
            }
            bail!("events/stream HTTP response must use text/event-stream");
        }

        // Register before the reader starts, so no frame can arrive for an
        // unknown subscription id. The reader's abort handle is published
        // right after the spawn; a cancellation that ran earlier is applied
        // to it then, so no reader is left waiting on a released stream.
        let reader_abort = Arc::new(ReaderAbort::default());
        let cancel: StreamCancelHook = {
            let reader_abort = Arc::clone(&reader_abort);
            Arc::new(move || reader_abort.cancel())
        };
        let stream = self
            .stream_router
            .register(id.clone(), capacity, Some(cancel));
        let router = Arc::clone(&self.stream_router);
        let notifications = self.notifications.clone();
        let reader_id = id.clone();
        let task = tokio::spawn(async move {
            Self::run_event_stream_reader(response, reader_id, router, notifications).await;
        });
        reader_abort.publish(task.abort_handle());
        Ok(stream)
    }

    pub async fn list_prompts_catalog(&self) -> Result<PromptsCatalog> {
        self.list_catalog::<Prompt, PromptsListResponse>("prompts/list")
            .await
    }

    /// Get a prompt
    pub async fn get_prompt(
        &self,
        name: &str,
        arguments: Option<JsonValue>,
    ) -> Result<GetPromptResult> {
        let params = serde_json::json!({
            "name": name,
            "arguments": arguments
        });

        let result = self.send_request("prompts/get", Some(params)).await?;

        serde_json::from_value(result).context("Failed to parse prompts/get result")
    }

    async fn ensure_event_stream(&self) -> Result<()> {
        if self.protocol_context.era == McpProtocolEra::Modern {
            return Ok(());
        }
        {
            let task_guard = self.event_stream_task.lock().await;
            if let Some(task) = task_guard.as_ref() {
                if !task.is_finished() {
                    return Ok(());
                }
            }
        }

        let mut task_guard = self.event_stream_task.lock().await;
        if let Some(task) = task_guard.as_ref() {
            if !task.is_finished() {
                return Ok(());
            }
        }
        if let Some(task) = task_guard.take() {
            let _ = task.await;
        }

        let response = self.open_event_stream().await?;
        *self.event_stream_error.lock().await = None;
        let notifications = self.notifications.clone();
        let stream_error = self.event_stream_error.clone();
        *task_guard = Some(tokio::spawn(async move {
            Self::run_streamable_event_reader(response, notifications, stream_error).await;
        }));
        Ok(())
    }

    async fn list_catalog<T, R>(&self, method: &str) -> Result<McpListCatalog<T>>
    where
        R: serde::de::DeserializeOwned + McpListPage<Item = T>,
    {
        let mut paginator = McpCatalogPaginator::new(method);
        loop {
            let params = paginator.next_request_params()?;
            let result = self
                .send_request(method, params)
                .await
                .with_context(|| format!("Failed to fetch {}", method))?;
            if !paginator.absorb_response::<R>(result)? {
                return Ok(paginator.finish());
            }
        }
    }

    async fn open_event_stream(&self) -> Result<reqwest::Response> {
        self.maybe_refresh_auth_token().await?;

        let mut response = self.send_get_event_stream_request().await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED
            && self.is_refreshable_profile().await
        {
            self.force_refresh_auth_token().await?;
            response = self.send_get_event_stream_request().await?;
        }

        let status = response.status();
        let www_authenticate = response
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();

        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            Self::map_http_error(status, &body, www_authenticate.as_deref())?;
            unreachable!("map_http_error should always return an error");
        }

        if !content_type.contains("text/event-stream") {
            let body = response.text().await.unwrap_or_default();
            bail!(
                "MCP HTTP event stream did not return text/event-stream: {}",
                body
            );
        }

        Ok(response)
    }

    async fn send_get_event_stream_request(&self) -> Result<reqwest::Response> {
        let session_id = self.session_id.lock().await.clone();
        self.send_with_managed_auth_retry("GET", |url| {
            let mut req = self
                .event_stream_client
                .get(url)
                .header("Accept", "text/event-stream");
            if let Some(session_id) = &session_id {
                req = req.header("mcp-session-id", session_id);
            }
            Ok(req)
        })
        .await
    }
}

impl Drop for McpHttpTransport {
    fn drop(&mut self) {
        self.stream_router.disconnect_all();
        if let Ok(mut guard) = self.event_stream_task.try_lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
            }
        }
    }
}

impl LegacySseTransport {
    pub fn with_auth(url: String, auth_profile: Option<Profile>) -> Result<Self> {
        Self::with_auth_and_timeout(
            url,
            auth_profile,
            Duration::from_secs(LEGACY_SSE_RESPONSE_TIMEOUT_SECS),
        )
    }

    pub fn with_auth_and_timeout(
        url: String,
        auth_profile: Option<Profile>,
        response_timeout: Duration,
    ) -> Result<Self> {
        Self::with_auth_timeout_and_handle(
            url,
            auth_profile,
            response_timeout,
            default_auth_handle(),
        )
    }

    /// Create a legacy SSE transport with a host-injected auth handle.
    pub fn with_auth_timeout_and_handle(
        url: String,
        auth_profile: Option<Profile>,
        response_timeout: Duration,
        auth_handle: Arc<dyn HttpAuthHandle>,
    ) -> Result<Self> {
        let parsed = url::Url::parse(&url).context("Invalid MCP server URL")?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            bail!(
                "Legacy MCP SSE transport only supports http:// and https:// URLs, got: {}",
                parsed.scheme()
            );
        }

        let client = build_resilient_http_client(
            std::time::Duration::from_secs(LEGACY_SSE_STREAM_TIMEOUT_SECS),
            "Legacy MCP SSE",
        )?;

        Ok(Self {
            client,
            connect_url: url,
            next_id: Arc::new(Mutex::new(1i64)),
            auth_profile: Arc::new(Mutex::new(auth_profile)),
            auth_handle,
            oauth_refresh_lock: Arc::new(Mutex::new(())),
            connect_lock: Arc::new(Mutex::new(())),
            session: Arc::new(Mutex::new(None)),
            notifications: Arc::new(Mutex::new(VecDeque::new())),
            event_stream_error: Arc::new(Mutex::new(None)),
            response_timeout,
        })
    }

    async fn ensure_connected(&self) -> Result<()> {
        {
            let mut session_guard = self.session.lock().await;
            if let Some(session) = session_guard.as_ref() {
                if !session.reader_task.is_finished() {
                    return Ok(());
                }
                *session_guard = None;
            }
        }

        let _connect_guard = self.connect_lock.lock().await;
        {
            let mut session_guard = self.session.lock().await;
            if let Some(session) = session_guard.as_ref() {
                if !session.reader_task.is_finished() {
                    return Ok(());
                }
                *session_guard = None;
            }
        }

        self.maybe_refresh_auth_token().await?;

        let mut response = self.send_bootstrap_request().await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED
            && self.is_refreshable_profile().await
        {
            self.force_refresh_auth_token().await?;
            response = self.send_bootstrap_request().await?;
        }

        let status = response.status();
        let www_authenticate = response
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return McpHttpTransport::map_http_error(status, &body, www_authenticate.as_deref())
                .map(|_| ());
        }

        if !content_type
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains("text/event-stream")
        {
            let body = response.text().await.unwrap_or_default();
            bail!(
                "Legacy SSE bootstrap did not return text/event-stream: {}",
                body
            );
        }

        let mut buffer = String::new();
        let mut messages_url = None;

        while messages_url.is_none() && buffer.len() < MAX_STREAM_BODY_BYTES {
            let chunk = response
                .chunk()
                .await
                .context("Failed to read legacy SSE bootstrap chunk")?;
            let Some(chunk) = chunk else {
                break;
            };

            buffer.push_str(&String::from_utf8_lossy(&chunk));
            for event in Self::drain_sse_events(&mut buffer)? {
                if event.event_type == "endpoint" {
                    let resolved = url::Url::parse(&self.connect_url)
                        .context("Invalid legacy SSE bootstrap URL")?
                        .join(event.data.trim())
                        .context("Failed to resolve legacy SSE messages endpoint")?;
                    let origin = url::Url::parse(&self.connect_url)
                        .context("Invalid legacy SSE bootstrap URL")?
                        .origin()
                        .ascii_serialization();
                    if resolved.origin().ascii_serialization() != origin {
                        bail!("Legacy SSE endpoint origin does not match bootstrap URL");
                    }
                    messages_url = Some(resolved.to_string());
                    break;
                }
            }
        }

        let messages_url =
            messages_url.context("Legacy SSE bootstrap stream did not emit endpoint event")?;
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let reader_task = tokio::spawn(Self::run_sse_reader(
            response,
            buffer,
            pending.clone(),
            self.notifications.clone(),
            self.event_stream_error.clone(),
        ));

        *self.session.lock().await = Some(LegacySseSession {
            messages_url,
            pending,
            reader_task,
        });

        Ok(())
    }

    async fn send_bootstrap_request(&self) -> Result<reqwest::Response> {
        let profile = self.auth_profile.lock().await.clone();
        let resolved =
            McpHttpTransport::resolve_request_auth("GET", &self.connect_url, profile.as_ref())?;
        let mut req = self
            .client
            .get(&resolved.url)
            .header("Accept", "text/event-stream");
        req = McpHttpTransport::apply_resolved_request_auth(req, &resolved);

        req.send().await.map_err(Into::into)
    }

    async fn send_request(&self, method: &str, params: Option<JsonValue>) -> Result<JsonValue> {
        self.ensure_connected().await?;
        self.maybe_refresh_auth_token().await?;

        let id = {
            let mut next_id = self.next_id.lock().await;
            let id = *next_id;
            *next_id += 1;
            id
        };

        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            method: method.to_string(),
            params,
            id: RequestId::Number(id),
        };

        let (messages_url, pending) = {
            let session = self.session.lock().await;
            let session = session
                .as_ref()
                .context("Legacy SSE transport not connected after bootstrap")?;
            (session.messages_url.clone(), session.pending.clone())
        };

        let (tx, rx) = tokio::sync::oneshot::channel();
        pending.lock().await.insert(request.id.clone(), tx);

        let mut response = match self.send_messages_request(&messages_url, &request).await {
            Ok(response) => response,
            Err(err) => {
                pending.lock().await.remove(&request.id);
                return Err(err).context("Failed to send legacy SSE HTTP request");
            }
        };

        if response.status() == reqwest::StatusCode::UNAUTHORIZED
            && self.is_refreshable_profile().await
        {
            self.force_refresh_auth_token().await?;
            response = match self.send_messages_request(&messages_url, &request).await {
                Ok(response) => response,
                Err(err) => {
                    pending.lock().await.remove(&request.id);
                    return Err(err).context("Failed to send legacy SSE HTTP retry request");
                }
            };
        }

        let status = response.status();
        let www_authenticate = response
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            pending.lock().await.remove(&request.id);
            return McpHttpTransport::map_http_error(status, &body, www_authenticate.as_deref());
        }

        let result = match tokio::time::timeout(self.response_timeout, rx).await {
            Ok(result) => result
                .context("Legacy SSE reader closed before delivering a response")?
                .map_err(PendingResponseError::into_anyhow)?,
            Err(_) => {
                pending.lock().await.remove(&request.id);
                bail!(
                    "Timed out waiting for legacy SSE response after {:?}",
                    self.response_timeout
                );
            }
        };

        Ok(result)
    }

    async fn send_messages_request(
        &self,
        messages_url: &str,
        request: &JsonRpcRequest,
    ) -> Result<reqwest::Response> {
        let profile = self.auth_profile.lock().await.clone();
        let resolved =
            McpHttpTransport::resolve_request_auth("POST", messages_url, profile.as_ref())?;
        let mut req = self
            .client
            .post(&resolved.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        req = McpHttpTransport::apply_resolved_request_auth(req, &resolved);

        req.json(request).send().await.map_err(Into::into)
    }

    async fn maybe_refresh_auth_token(&self) -> Result<()> {
        let mut profile = self.auth_profile.lock().await.clone();
        if let Some(active) = profile.as_mut() {
            let refreshed = self
                .auth_handle
                .refresh_effective_auth_profile(
                    active,
                    &self.client,
                    false,
                    60,
                    Some(&self.connect_url),
                )
                .await?;
            if refreshed {
                self.auth_handle.persist_profile_update(active).await?;
                *self.auth_profile.lock().await = Some(active.clone());
            }
        }

        Ok(())
    }

    async fn is_refreshable_profile(&self) -> bool {
        self.auth_handle
            .supports_refresh_retry(self.auth_profile.lock().await.as_ref())
    }

    async fn force_refresh_auth_token(&self) -> Result<()> {
        let _refresh_guard = self.oauth_refresh_lock.lock().await;
        let mut profile = self.auth_profile.lock().await.clone().ok_or_else(|| {
            McpAuthError::OAuthRequired("No authentication profile available".to_string())
        })?;
        self.auth_handle
            .refresh_effective_auth_profile(
                &mut profile,
                &self.client,
                true,
                60,
                Some(&self.connect_url),
            )
            .await?;
        self.auth_handle.persist_profile_update(&profile).await?;
        *self.auth_profile.lock().await = Some(profile);
        Ok(())
    }

    async fn initialize(&self) -> Result<InitializeResult> {
        let params = serde_json::json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {
                "roots": {
                    "listChanged": true
                }
            },
            "clientInfo": {
                "name": "uxc",
                "version": env!("CARGO_PKG_VERSION")
            }
        });

        let result = self.send_request("initialize", Some(params)).await?;
        serde_json::from_value(result).context("Failed to parse initialize result")
    }

    /// Send the `notifications/initialized` JSON-RPC notification over the
    /// legacy SSE POST channel. Mirrors `McpHttpTransport::initialized` but
    /// targets the session's `messages_url`.
    async fn initialized(&self) -> Result<()> {
        self.ensure_connected().await?;
        self.maybe_refresh_auth_token().await?;

        let notification = JsonRpcNotification {
            jsonrpc: "2.0".to_string(),
            method: "notifications/initialized".to_string(),
            params: None,
        };

        let messages_url = {
            let session = self.session.lock().await;
            session
                .as_ref()
                .context("Legacy SSE transport not connected after bootstrap")?
                .messages_url
                .clone()
        };

        tracing::debug!(
            "Sending legacy SSE MCP notification: {} to {}",
            notification.method,
            messages_url
        );

        let response = self
            .send_messages_notification(&messages_url, &notification)
            .await
            .context("Failed to send legacy SSE HTTP notification")?;

        let status = response.status();
        if !status.is_success() {
            let www_authenticate = response
                .headers()
                .get(reqwest::header::WWW_AUTHENTICATE)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            let body = response.text().await.unwrap_or_default();
            McpHttpTransport::map_http_error(status, &body, www_authenticate.as_deref())?;
            unreachable!("map_http_error should always return an error");
        }

        Ok(())
    }

    async fn send_messages_notification(
        &self,
        messages_url: &str,
        notification: &JsonRpcNotification,
    ) -> Result<reqwest::Response> {
        let profile = self.auth_profile.lock().await.clone();
        let resolved =
            McpHttpTransport::resolve_request_auth("POST", messages_url, profile.as_ref())?;
        let mut req = self
            .client
            .post(&resolved.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        req = McpHttpTransport::apply_resolved_request_auth(req, &resolved);

        req.json(notification).send().await.map_err(Into::into)
    }

    async fn list_tools(&self) -> Result<Vec<Tool>> {
        Ok(self.list_tools_catalog().await?.items)
    }

    async fn list_tools_catalog(&self) -> Result<ToolsCatalog> {
        self.list_catalog::<Tool, ToolsListResponse>("tools/list")
            .await
    }

    async fn read_resource(&self, uri: &str) -> Result<ResourceContents> {
        let params = serde_json::json!({
            "uri": uri
        });
        let result = self.send_request("resources/read", Some(params)).await?;
        parse_read_resource_result(result)
    }

    async fn call_tool(&self, name: &str, arguments: Option<JsonValue>) -> Result<ToolCallResult> {
        let params = match arguments {
            Some(arguments) => serde_json::json!({
                "name": name,
                "arguments": arguments
            }),
            None => serde_json::json!({
                "name": name,
                "arguments": {}
            }),
        };

        let result = self.send_request("tools/call", Some(params)).await?;
        serde_json::from_value(result).context("Failed to parse tools/call result")
    }

    async fn subscribe_resource(&self, uri: &str) -> Result<()> {
        let params = serde_json::json!({
            "uri": uri
        });
        let _ = self
            .send_request("resources/subscribe", Some(params))
            .await?;
        Ok(())
    }

    async fn unsubscribe_resource(&self, uri: &str) -> Result<()> {
        let params = serde_json::json!({
            "uri": uri
        });
        let _ = self
            .send_request("resources/unsubscribe", Some(params))
            .await?;
        Ok(())
    }

    async fn drain_notifications(&self) -> Vec<JsonRpcNotification> {
        let mut queue = self.notifications.lock().await;
        queue.drain(..).collect()
    }

    async fn take_stream_error(&self) -> Option<String> {
        self.event_stream_error.lock().await.take()
    }

    async fn list_resources(&self) -> Result<Vec<Resource>> {
        Ok(self.list_resources_catalog().await?.items)
    }

    async fn list_resources_catalog(&self) -> Result<ResourcesCatalog> {
        self.list_catalog::<Resource, ResourcesListResponse>("resources/list")
            .await
    }

    async fn list_prompts(&self) -> Result<Vec<Prompt>> {
        Ok(self.list_prompts_catalog().await?.items)
    }

    async fn list_prompts_catalog(&self) -> Result<PromptsCatalog> {
        self.list_catalog::<Prompt, PromptsListResponse>("prompts/list")
            .await
    }

    async fn list_catalog<T, R>(&self, method: &str) -> Result<McpListCatalog<T>>
    where
        R: serde::de::DeserializeOwned + McpListPage<Item = T>,
    {
        let mut paginator = McpCatalogPaginator::new(method);
        loop {
            let params = paginator.next_request_params()?;
            let result = self
                .send_request(method, params)
                .await
                .with_context(|| format!("Failed to fetch {}", method))?;
            if !paginator.absorb_response::<R>(result)? {
                return Ok(paginator.finish());
            }
        }
    }

    async fn run_sse_reader(
        mut response: reqwest::Response,
        mut buffer: String,
        pending: PendingResponses,
        notifications: Arc<Mutex<VecDeque<JsonRpcNotification>>>,
        stream_error: Arc<Mutex<Option<String>>>,
    ) {
        loop {
            match Self::drain_sse_events(&mut buffer) {
                Ok(events) => {
                    for event in events {
                        if event.event_type != "message" {
                            continue;
                        }

                        match serde_json::from_str::<JsonValue>(&event.data) {
                            Ok(value) => {
                                let notifications_only =
                                    match McpHttpTransport::notifications_from_json(&value) {
                                        Ok(parsed) => parsed,
                                        Err(err) => {
                                            McpHttpTransport::set_stream_error(
                                                &stream_error,
                                                format!(
                                                    "Failed to parse legacy SSE event payload: {}",
                                                    err
                                                ),
                                            )
                                            .await;
                                            Self::fail_pending(
                                                &pending,
                                                "Legacy SSE stream failed".to_string(),
                                            )
                                            .await;
                                            return;
                                        }
                                    };
                                if !notifications_only.is_empty() {
                                    for notification in notifications_only {
                                        McpHttpTransport::push_notification(
                                            &notifications,
                                            notification,
                                        )
                                        .await;
                                    }
                                    continue;
                                }

                                match serde_json::from_value::<JsonRpcResponse>(value) {
                                    Ok(message) => {
                                        let payload = if let Some(error) = message.error {
                                            Err(PendingResponseError::Structured(
                                                structured_error_from_jsonrpc_error(
                                                    error.code,
                                                    &error.message,
                                                    error.data.as_ref(),
                                                    "EXECUTION_FAILED",
                                                )
                                                .payload(),
                                            ))
                                        } else {
                                            message
                                                .result
                                                .context("MCP server response missing result field")
                                                .map_err(|err| {
                                                    PendingResponseError::Message(err.to_string())
                                                })
                                        };

                                        if let Some(sender) =
                                            pending.lock().await.remove(&message.id)
                                        {
                                            let _ = sender.send(payload);
                                        }
                                    }
                                    Err(err) => {
                                        tracing::debug!(
                                            "Ignoring malformed legacy SSE message event: {}",
                                            err
                                        );
                                    }
                                }
                            }
                            Err(err) => {
                                tracing::debug!(
                                    "Ignoring malformed legacy SSE message event: {}",
                                    err
                                );
                            }
                        };
                    }
                }
                Err(err) => {
                    McpHttpTransport::set_stream_error(
                        &stream_error,
                        format!("Failed to parse legacy SSE event stream: {}", err),
                    )
                    .await;
                    Self::fail_pending(
                        &pending,
                        format!("Failed to parse legacy SSE event stream: {}", err),
                    )
                    .await;
                    return;
                }
            }

            match response.chunk().await {
                Ok(Some(chunk)) => buffer.push_str(&String::from_utf8_lossy(&chunk)),
                Ok(None) => {
                    McpHttpTransport::set_stream_error(
                        &stream_error,
                        "Legacy SSE stream closed".to_string(),
                    )
                    .await;
                    Self::fail_pending(&pending, "Legacy SSE stream closed".to_string()).await;
                    return;
                }
                Err(err) => {
                    McpHttpTransport::set_stream_error(
                        &stream_error,
                        format!("Failed to read legacy SSE stream chunk: {}", err),
                    )
                    .await;
                    Self::fail_pending(
                        &pending,
                        format!("Failed to read legacy SSE stream chunk: {}", err),
                    )
                    .await;
                    return;
                }
            }
        }
    }

    async fn fail_pending(pending: &PendingResponses, message: String) {
        let senders = {
            let mut guard = pending.lock().await;
            std::mem::take(&mut *guard)
        };

        for (_, sender) in senders {
            let _ = sender.send(Err(PendingResponseError::Message(message.clone())));
        }
    }

    // Minimal SSE parser for MCP-compatible event streams. It ignores directives and comments
    // we do not currently use and only extracts complete `event:` / `data:` blocks.
    fn drain_sse_events(buffer: &mut String) -> Result<Vec<SseEvent>> {
        let mut events = Vec::new();
        let mut consumed = 0usize;

        while let Some(delim_len) = Self::find_sse_event_delimiter(&buffer[consumed..]) {
            let event_block = &buffer[consumed..consumed + delim_len];
            consumed += delim_len;
            consumed += if buffer[consumed..].starts_with("\r\n\r\n") {
                4
            } else {
                2
            };

            let mut event_type = None;
            let mut data_lines = Vec::new();

            for line in event_block.lines() {
                let line = line.trim_end_matches('\r');
                if line.starts_with(':') || line.starts_with("retry:") || line.starts_with("id:") {
                    continue;
                } else if let Some(value) = line.strip_prefix("event:") {
                    event_type = Some(value.trim().to_string());
                } else if let Some(value) = line.strip_prefix("data:") {
                    data_lines.push(value.trim_start().to_string());
                }
            }

            if !data_lines.is_empty() {
                events.push(SseEvent {
                    event_type: event_type.unwrap_or_else(|| "message".to_string()),
                    data: data_lines.join("\n"),
                });
            }
        }

        if consumed > 0 {
            buffer.drain(..consumed);
        }

        Ok(events)
    }

    fn find_sse_event_delimiter(input: &str) -> Option<usize> {
        input.find("\r\n\r\n").or_else(|| input.find("\n\n"))
    }
}

impl Drop for LegacySseTransport {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.session.try_lock() {
            if let Some(session) = guard.take() {
                session.reader_task.abort();
            }
        }
    }
}

impl McpRemoteTransport {
    pub fn protocol_era(&self) -> McpProtocolEra {
        match self {
            Self::Streamable(transport) => transport.protocol_context.era,
            Self::Legacy(_) => McpProtocolEra::Legacy,
        }
    }

    pub fn with_auth(
        resolved: ResolvedMcpHttpTransport,
        auth_profile: Option<Profile>,
    ) -> Result<Self> {
        Self::with_auth_and_timeout(resolved, auth_profile, std::time::Duration::from_secs(30))
    }

    pub fn with_auth_and_timeout(
        resolved: ResolvedMcpHttpTransport,
        auth_profile: Option<Profile>,
        request_timeout: Duration,
    ) -> Result<Self> {
        Self::with_auth_timeout_and_handle(
            resolved,
            auth_profile,
            request_timeout,
            default_auth_handle(),
        )
    }

    /// Create a remote transport with a host-injected auth handle.
    pub fn with_auth_timeout_and_handle(
        resolved: ResolvedMcpHttpTransport,
        auth_profile: Option<Profile>,
        request_timeout: Duration,
        auth_handle: Arc<dyn HttpAuthHandle>,
    ) -> Result<Self> {
        match resolved.mode {
            McpHttpMode::ModernStreamableHttp => Ok(Self::Streamable(
                McpHttpTransport::with_auth_handle_and_era(
                    resolved.connect_url,
                    auth_profile,
                    request_timeout,
                    auth_handle,
                    McpProtocolEra::Modern,
                )?,
            )),
            McpHttpMode::LegacyStreamableHttp => {
                Ok(Self::Streamable(McpHttpTransport::with_auth_handle(
                    resolved.connect_url,
                    auth_profile,
                    request_timeout,
                    auth_handle,
                )?))
            }
            McpHttpMode::LegacySse => Ok(Self::Legacy(
                LegacySseTransport::with_auth_timeout_and_handle(
                    resolved.connect_url,
                    auth_profile,
                    request_timeout,
                    auth_handle,
                )?,
            )),
        }
    }

    pub async fn initialize(&self) -> Result<InitializeResult> {
        match self {
            Self::Streamable(transport) => transport.initialize().await,
            Self::Legacy(transport) => transport.initialize().await,
        }
    }

    /// Send the `notifications/initialized` acknowledgement required by the
    /// MCP lifecycle spec after `initialize` returns successfully.
    pub async fn initialized(&self) -> Result<()> {
        match self {
            Self::Streamable(transport) => transport.initialized().await,
            Self::Legacy(transport) => transport.initialized().await,
        }
    }

    pub async fn list_tools(&self) -> Result<Vec<Tool>> {
        match self {
            Self::Streamable(transport) => transport.list_tools().await,
            Self::Legacy(transport) => transport.list_tools().await,
        }
    }

    pub async fn list_tools_catalog(&self) -> Result<ToolsCatalog> {
        match self {
            Self::Streamable(transport) => transport.list_tools_catalog().await,
            Self::Legacy(transport) => transport.list_tools_catalog().await,
        }
    }

    pub async fn call_events(
        &self,
        method: &str,
        params: JsonValue,
        capabilities: &JsonValue,
    ) -> Result<JsonValue> {
        match self {
            Self::Streamable(transport) => {
                transport.call_events(method, params, capabilities).await
            }
            Self::Legacy(transport) => transport.send_request(method, Some(params)).await,
        }
    }

    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Option<JsonValue>,
    ) -> Result<ToolCallResult> {
        match self {
            Self::Streamable(transport) => transport.call_tool(name, arguments).await,
            Self::Legacy(transport) => transport.call_tool(name, arguments).await,
        }
    }

    pub async fn call_tool_with_options(
        &self,
        name: &str,
        arguments: Option<JsonValue>,
        options: &McpExecutionOptions,
    ) -> Result<ToolCallResult> {
        match self {
            Self::Streamable(transport) => {
                transport
                    .call_tool_with_options(name, arguments, options)
                    .await
            }
            Self::Legacy(transport) => transport.call_tool(name, arguments).await,
        }
    }

    pub async fn read_resource(&self, uri: &str) -> Result<ResourceContents> {
        match self {
            Self::Streamable(transport) => transport.read_resource(uri).await,
            Self::Legacy(transport) => transport.read_resource(uri).await,
        }
    }

    pub async fn subscribe_resource(&self, uri: &str) -> Result<()> {
        match self {
            Self::Streamable(transport) => transport.subscribe_resource(uri).await,
            Self::Legacy(transport) => transport.subscribe_resource(uri).await,
        }
    }

    pub async fn start_subscription(&self, filter: SubscriptionFilter) -> Result<RequestId> {
        match self {
            Self::Streamable(transport) => transport.start_subscription(filter).await,
            Self::Legacy(_) => bail!("subscriptions/listen requires modern MCP"),
        }
    }

    pub async fn ensure_notification_stream(&self) -> Result<()> {
        match self {
            Self::Streamable(transport) => transport.ensure_event_stream().await,
            Self::Legacy(_) => Ok(()),
        }
    }

    pub async fn unsubscribe_resource(&self, uri: &str) -> Result<()> {
        match self {
            Self::Streamable(transport) => transport.unsubscribe_resource(uri).await,
            Self::Legacy(transport) => transport.unsubscribe_resource(uri).await,
        }
    }

    pub async fn list_resources_catalog(&self) -> Result<ResourcesCatalog> {
        match self {
            Self::Streamable(transport) => transport.list_resources_catalog().await,
            Self::Legacy(transport) => transport.list_resources_catalog().await,
        }
    }

    pub async fn list_prompts_catalog(&self) -> Result<PromptsCatalog> {
        match self {
            Self::Streamable(transport) => transport.list_prompts_catalog().await,
            Self::Legacy(transport) => transport.list_prompts_catalog().await,
        }
    }

    pub async fn drain_notifications(&self) -> Vec<JsonRpcNotification> {
        match self {
            Self::Streamable(transport) => transport.drain_notifications().await,
            Self::Legacy(transport) => transport.drain_notifications().await,
        }
    }

    pub async fn take_stream_error(&self) -> Option<String> {
        match self {
            Self::Streamable(transport) => transport.take_stream_error().await,
            Self::Legacy(transport) => transport.take_stream_error().await,
        }
    }

    pub async fn shutdown_notification_stream(&self) {
        match self {
            Self::Streamable(transport) => transport.shutdown_event_stream().await,
            Self::Legacy(_) => {}
        }
    }
}

enum ProbeAttemptResult {
    Success(McpHttpMode),
    LegacyBootstrapRequired(String),
    Unauthorized(String),
    NotMcp(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::StructuredError;
    use crate::profile::{AuthType, OAuthFlow, OAuthProfile, Profile};
    use hyper::service::{make_service_fn, service_fn};
    use hyper::{Body, Method, Request, Response, Server, StatusCode};
    use serde_json::json;
    use std::convert::Infallible;
    use std::net::TcpListener;
    use std::sync::{Mutex as StdMutex, MutexGuard};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tempfile::TempDir;
    use tokio::sync::{mpsc, oneshot};
    use tokio_stream::wrappers::UnboundedReceiverStream;

    fn home_env_lock() -> &'static StdMutex<()> {
        // HOME and UXC_CREDENTIALS_FILE both steer the credentials store;
        // share one crate-wide lock so env-touching test modules serialize.
        static LOCK: std::sync::OnceLock<StdMutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| StdMutex::new(()))
    }

    async fn settles_cancelled(task: JoinHandle<()>) -> bool {
        // An aborted task settles at once; a running one would hit the bound.
        matches!(
            tokio::time::timeout(Duration::from_secs(5), task).await,
            Ok(Err(err)) if err.is_cancelled()
        )
    }

    #[tokio::test]
    async fn a_reader_cancelled_before_its_handle_is_published_is_aborted_then() {
        let abort = ReaderAbort::default();
        // The stream was released while the reader was not spawned yet.
        abort.cancel();
        let task = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        abort.publish(task.abort_handle());
        assert!(settles_cancelled(task).await);
    }

    #[tokio::test]
    async fn a_published_reader_handle_is_aborted_by_a_later_cancellation() {
        let abort = ReaderAbort::default();
        let task = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        abort.publish(task.abort_handle());
        abort.cancel();
        abort.cancel();
        assert!(settles_cancelled(task).await);
    }

    struct TestEnv {
        _home_guard: MutexGuard<'static, ()>,
        _temp_dir: TempDir,
        previous_home: Option<std::ffi::OsString>,
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            match &self.previous_home {
                Some(prev) => std::env::set_var("HOME", prev),
                None => std::env::remove_var("HOME"),
            }
        }
    }

    fn setup_test_env() -> TestEnv {
        let guard = home_env_lock()
            .lock()
            .expect("Failed to lock HOME env guard");
        let temp_dir = TempDir::new().expect("Failed to create temp dir");
        let previous_home = std::env::var_os("HOME");
        std::env::set_var("HOME", temp_dir.path());

        TestEnv {
            _home_guard: guard,
            _temp_dir: temp_dir,
            previous_home,
        }
    }

    fn now_unix() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::from_secs(0))
            .as_secs() as i64
    }

    type LegacySseSender = mpsc::UnboundedSender<Result<hyper::body::Bytes, Infallible>>;

    #[derive(Clone, Default)]
    struct LegacySseTestState {
        sender: Arc<tokio::sync::Mutex<Option<LegacySseSender>>>,
    }

    struct LegacySseTestServer {
        base_url: String,
        shutdown: Option<oneshot::Sender<()>>,
        task: JoinHandle<()>,
    }

    impl Drop for LegacySseTestServer {
        fn drop(&mut self) {
            if let Some(shutdown) = self.shutdown.take() {
                let _ = shutdown.send(());
            }
            self.task.abort();
        }
    }

    async fn spawn_legacy_sse_test_server() -> LegacySseTestServer {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind legacy SSE test server");
        let addr = listener.local_addr().expect("legacy SSE test addr");
        let state = LegacySseTestState::default();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();

        let make_svc = make_service_fn(move |_| {
            let state = state.clone();
            async move {
                Ok::<_, Infallible>(service_fn(move |req| {
                    let state = state.clone();
                    async move { Ok::<_, Infallible>(legacy_sse_test_response(req, state).await) }
                }))
            }
        });

        let server = Server::from_tcp(listener)
            .expect("legacy SSE test server from tcp")
            .serve(make_svc)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            });

        let task = tokio::spawn(async move {
            let _ = server.await;
        });

        LegacySseTestServer {
            base_url: format!("http://{}", addr),
            shutdown: Some(shutdown_tx),
            task,
        }
    }

    async fn legacy_sse_test_response(
        req: Request<Body>,
        state: LegacySseTestState,
    ) -> Response<Body> {
        let path = req.uri().path().to_string();
        let query = req.uri().query().unwrap_or_default().to_string();

        match (req.method(), path.as_str()) {
            (&Method::POST, "/sse") => Response::builder()
                .status(StatusCode::METHOD_NOT_ALLOWED)
                .header("allow", "GET,HEAD")
                .body(Body::empty())
                .expect("method not allowed response"),
            (&Method::GET, "/sse") => {
                let (tx, rx) = mpsc::unbounded_channel();
                *state.sender.lock().await = Some(tx.clone());
                tx.send(Ok(hyper::body::Bytes::from(
                    "event: endpoint\ndata: /messages?sessionId=test-session\n\n",
                )))
                .expect("bootstrap event");

                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(Body::wrap_stream(UnboundedReceiverStream::new(rx)))
                    .expect("legacy sse response")
            }
            (&Method::POST, "/messages") if query == "sessionId=test-session" => {
                let body = hyper::body::to_bytes(req.into_body())
                    .await
                    .expect("legacy message body");
                let request: JsonRpcRequest =
                    serde_json::from_slice(&body).expect("legacy JSON-RPC request");

                let response_payload = match request.method.as_str() {
                    "initialize" => serde_json::json!({
                        "jsonrpc":"2.0",
                        "id": request.id,
                        "result": {
                            "protocolVersion":"2024-11-05",
                            "capabilities":{"tools":{"listChanged":false}},
                            "serverInfo":{"name":"legacy-test","version":"1.0"}
                        }
                    }),
                    "tools/list" => serde_json::json!({
                        "jsonrpc":"2.0",
                        "id": request.id,
                        "result": {
                            "tools": [{
                                "name":"legacy_tool",
                                "description":"Legacy test tool",
                                "inputSchema":{"type":"object"}
                            }]
                        }
                    }),
                    "tools/call" => serde_json::json!({
                        "jsonrpc":"2.0",
                        "id": request.id,
                        "result": {
                            "content": [{"type":"text","text":"legacy-ok"}]
                        }
                    }),
                    other => serde_json::json!({
                        "jsonrpc":"2.0",
                        "id": request.id,
                        "error": {"code": -32601, "message": format!("unknown method: {}", other)}
                    }),
                };

                let sender = state
                    .sender
                    .lock()
                    .await
                    .clone()
                    .expect("active SSE sender");
                sender
                    .send(Ok(hyper::body::Bytes::from(format!(
                        "event: message\ndata: {}\n\n",
                        response_payload
                    ))))
                    .expect("legacy message event");

                Response::builder()
                    .status(StatusCode::ACCEPTED)
                    .body(Body::empty())
                    .expect("legacy accepted response")
            }
            _ => Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::empty())
                .expect("not found response"),
        }
    }

    // ===== URL Validation Tests =====

    #[test]
    fn new_with_valid_http_url_succeeds() {
        let transport = McpHttpTransport::new("http://localhost:3000/mcp".to_string());
        assert!(transport.is_ok());
    }

    #[test]
    fn new_with_valid_https_url_succeeds() {
        let transport = McpHttpTransport::new("https://example.com/mcp".to_string());
        assert!(transport.is_ok());
    }

    #[test]
    fn new_with_invalid_url_fails() {
        let transport = McpHttpTransport::new("not-a-url".to_string());
        assert!(transport.is_err());
        let err_msg = transport.unwrap_err().to_string();
        assert!(err_msg.contains("Invalid MCP server URL"));
    }

    #[test]
    fn modern_header_value_encoding_handles_unsafe_and_sentinel_values() {
        assert_eq!(
            McpHttpTransport::encode_header_value("us-west1")
                .unwrap()
                .to_str()
                .unwrap(),
            "us-west1"
        );
        assert_eq!(
            McpHttpTransport::encode_header_value("Hello, 世界")
                .unwrap()
                .to_str()
                .unwrap(),
            "=?base64?SGVsbG8sIOS4lueVjA==?="
        );
        assert_eq!(
            McpHttpTransport::encode_header_value(" padded ")
                .unwrap()
                .to_str()
                .unwrap(),
            "=?base64?IHBhZGRlZCA=?="
        );
        assert_eq!(
            McpHttpTransport::encode_header_value("=?base64?literal?=")
                .unwrap()
                .to_str()
                .unwrap(),
            "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="
        );
    }

    #[test]
    fn tool_header_mappings_accept_nested_properties() {
        let tool: Tool = serde_json::from_value(json!({
            "name": "execute",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "routing": {
                        "type": "object",
                        "properties": {
                            "region": {
                                "type": "string",
                                "x-mcp-header": "Region"
                            }
                        }
                    },
                    "priority": {
                        "type": "integer",
                        "x-mcp-header": "Priority"
                    }
                }
            }
        }))
        .unwrap();

        let mut mappings = McpHttpTransport::tool_header_mappings(&tool).unwrap();
        mappings.sort_by(|left, right| left.path.cmp(&right.path));
        assert_eq!(mappings.len(), 2);
        assert_eq!(mappings[0].path, ["priority"]);
        assert_eq!(mappings[1].path, ["routing", "region"]);
    }

    #[test]
    fn tool_header_mappings_reject_invalid_annotations() {
        for schema in [
            json!({
                "type": "object",
                "properties": {
                    "value": {"type": "number", "x-mcp-header": "Value"}
                }
            }),
            json!({
                "type": "object",
                "properties": {
                    "first": {"type": "string", "x-mcp-header": "Region"},
                    "second": {"type": "string", "x-mcp-header": "region"}
                }
            }),
            json!({
                "type": "object",
                "oneOf": [{
                    "properties": {
                        "value": {"type": "string", "x-mcp-header": "Value"}
                    }
                }]
            }),
        ] {
            let tool: Tool = serde_json::from_value(json!({
                "name": "invalid",
                "inputSchema": schema
            }))
            .unwrap();
            assert!(McpHttpTransport::tool_header_mappings(&tool).is_err());
        }
    }

    #[tokio::test]
    async fn modern_request_sends_metadata_and_standard_headers_without_session() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/")
            .match_header("mcp-protocol-version", MCP_MODERN_PROTOCOL_VERSION)
            .match_header("mcp-method", "resources/read")
            .match_header("mcp-name", "file:///tmp/example")
            .match_header("mcp-session-id", mockito::Matcher::Missing)
            .match_body(mockito::Matcher::PartialJson(json!({
                "method": "resources/read",
                "params": {
                    "uri": "file:///tmp/example",
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": MCP_MODERN_PROTOCOL_VERSION
                    }
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"jsonrpc":"2.0","id":1,"result":{"contents":[{"uri":"file:///tmp/example","text":"ok"}]}}"#,
            )
            .expect(1)
            .create_async()
            .await;

        let transport = McpHttpTransport::with_auth_timeout_and_era(
            server.url(),
            None,
            Duration::from_secs(5),
            McpProtocolEra::Modern,
        )
        .unwrap();
        transport
            .read_resource("file:///tmp/example")
            .await
            .unwrap();
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn modern_discover_without_session_omits_session_header_on_subsequent_requests() {
        let mut server = mockito::Server::new_async().await;
        let discover = server
            .mock("POST", "/")
            .match_header("mcp-protocol-version", MCP_MODERN_PROTOCOL_VERSION)
            .match_header("mcp-method", "server/discover")
            .match_header("mcp-session-id", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"supportedVersions":["2026-07-28"],"capabilities":{"tools":{}},"serverInfo":{"name":"modern-stateless","version":"1"}}}"#)
            .expect(1)
            .create_async()
            .await;
        let list = server
            .mock("POST", "/")
            .match_header("mcp-protocol-version", MCP_MODERN_PROTOCOL_VERSION)
            .match_header("mcp-method", "tools/list")
            .match_header("mcp-session-id", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}}"#)
            .expect(1)
            .create_async()
            .await;
        let call = server
            .mock("POST", "/")
            .match_header("mcp-protocol-version", MCP_MODERN_PROTOCOL_VERSION)
            .match_header("mcp-method", "tools/call")
            .match_header("mcp-name", "echo")
            .match_header("mcp-session-id", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"pong"}]}}"#,
            )
            .expect(1)
            .create_async()
            .await;

        let mut transport =
            McpHttpTransport::embedded(server.url(), None, Duration::from_secs(5)).unwrap();
        let init = transport.initialize_embedded().await.unwrap();
        assert_eq!(init.protocolVersion, MCP_MODERN_PROTOCOL_VERSION);
        let tools = transport.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");
        let result = transport.call_tool("echo", None).await.unwrap();
        assert_eq!(result.content[0].as_value()["text"], "pong");
        transport.close_embedded().await.unwrap();

        discover.assert_async().await;
        list.assert_async().await;
        call.assert_async().await;
    }

    #[tokio::test]
    async fn modern_strict_session_captures_discover_session_and_rejects_missing_or_wrong_session()
    {
        use hyper::service::{make_service_fn, service_fn};
        use hyper::{Body, Method, Request, Response, Server, StatusCode};
        use std::convert::Infallible;

        const STRICT_SESSION: &str = "modern-strict-session-42";

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());

        let server = Server::from_tcp(listener)
            .unwrap()
            .serve(make_service_fn(|_| async {
                Ok::<_, Infallible>(service_fn(|req: Request<Body>| async move {
                    let method_http = req.method().clone();
                    let headers = req.headers().clone();
                    let body = hyper::body::to_bytes(req.into_body()).await.unwrap();
                    let rpc: JsonValue = serde_json::from_slice(&body).unwrap_or(JsonValue::Null);
                    let rpc_method = rpc["method"].as_str().unwrap_or("");
                    let session_hdr = headers.get("mcp-session-id").and_then(|v| v.to_str().ok());
                    let proto_hdr = headers
                        .get("mcp-protocol-version")
                        .and_then(|v| v.to_str().ok());

                    if method_http == Method::DELETE {
                        if session_hdr != Some(STRICT_SESSION) {
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::NOT_FOUND)
                                    .body(Body::from("missing or invalid session"))
                                    .unwrap(),
                            );
                        }
                        return Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::NO_CONTENT)
                                .body(Body::empty())
                                .unwrap(),
                        );
                    }

                    if rpc_method == "server/discover" {
                        if proto_hdr != Some(MCP_MODERN_PROTOCOL_VERSION)
                            || headers.get("mcp-method").and_then(|v| v.to_str().ok())
                                != Some("server/discover")
                        {
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::BAD_REQUEST)
                                    .body(Body::from("missing modern headers"))
                                    .unwrap(),
                            );
                        }
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": rpc["id"],
                            "result": {
                                "supportedVersions": [MCP_MODERN_PROTOCOL_VERSION],
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": "strict-modern", "version": "1"}
                            }
                        });
                        return Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .header("Mcp-Session-Id", STRICT_SESSION)
                                .body(Body::from(reply.to_string()))
                                .unwrap(),
                        );
                    }

                    // Strict session enforcement: reject missing or mismatched session.
                    if session_hdr != Some(STRICT_SESSION) {
                        return Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .body(Body::from("missing or invalid session"))
                                .unwrap(),
                        );
                    }
                    if proto_hdr != Some(MCP_MODERN_PROTOCOL_VERSION)
                        || headers.get("mcp-method").and_then(|v| v.to_str().ok())
                            != Some(rpc_method)
                    {
                        return Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::BAD_REQUEST)
                                .body(Body::from("missing modern headers"))
                                .unwrap(),
                        );
                    }

                    let result = match rpc_method {
                        "tools/list" => json!({
                            "tools": [{"name": "echo", "inputSchema": {"type": "object"}}]
                        }),
                        "tools/call" => {
                            if headers.get("mcp-name").and_then(|v| v.to_str().ok()) != Some("echo")
                            {
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::BAD_REQUEST)
                                        .body(Body::from("missing mcp-name header"))
                                        .unwrap(),
                                );
                            }
                            json!({
                                "content": [{"type": "text", "text": "strict-ok"}]
                            })
                        }
                        _ => {
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::BAD_REQUEST)
                                    .body(Body::from("unexpected method"))
                                    .unwrap(),
                            );
                        }
                    };
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": rpc["id"],
                        "result": result
                    });
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "application/json")
                            .body(Body::from(reply.to_string()))
                            .unwrap(),
                    )
                }))
            }));
        let server_task = tokio::spawn(async move {
            let _ = server.await;
        });

        // Prove the strict mock rejects missing and wrong Mcp-Session-Id headers.
        let raw_client = Client::new();
        let list_payload = json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/list",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": MCP_MODERN_PROTOCOL_VERSION
                }
            }
        });
        let missing_resp = raw_client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", MCP_MODERN_PROTOCOL_VERSION)
            .header("Mcp-Method", "tools/list")
            .json(&list_payload)
            .send()
            .await
            .unwrap();
        assert_eq!(missing_resp.status(), reqwest::StatusCode::NOT_FOUND);

        let wrong_resp = raw_client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", MCP_MODERN_PROTOCOL_VERSION)
            .header("Mcp-Method", "tools/list")
            .header("Mcp-Session-Id", "wrong-session")
            .json(&list_payload)
            .send()
            .await
            .unwrap();
        assert_eq!(wrong_resp.status(), reqwest::StatusCode::NOT_FOUND);

        // Embedded transport captures Mcp-Session-Id from Modern server/discover and forwards it.
        let mut transport =
            McpHttpTransport::embedded(url.clone(), None, Duration::from_secs(5)).unwrap();
        let init = transport.initialize_embedded().await.unwrap();
        assert_eq!(init.protocolVersion, MCP_MODERN_PROTOCOL_VERSION);
        let tools = transport.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");
        let call_result = transport.call_tool("echo", None).await.unwrap();
        assert_eq!(call_result.content[0].as_value()["text"], "strict-ok");
        transport.close_embedded().await.unwrap();

        // Non-embedded Modern transport also captures and forwards Mcp-Session-Id.
        let non_embedded = McpHttpTransport::with_auth_timeout_and_era(
            url,
            None,
            Duration::from_secs(5),
            McpProtocolEra::Modern,
        )
        .unwrap();
        let init = non_embedded.initialize().await.unwrap();
        assert_eq!(init.protocolVersion, MCP_MODERN_PROTOCOL_VERSION);
        let tools = non_embedded.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        let call_result = non_embedded.call_tool("echo", None).await.unwrap();
        assert_eq!(call_result.content[0].as_value()["text"], "strict-ok");

        server_task.abort();
    }

    #[tokio::test]
    async fn failed_modern_discover_does_not_leak_session_into_legacy_fallback() {
        let mut server = mockito::Server::new_async().await;
        let discover = server
            .mock("POST", "/")
            .match_header("mcp-method", "server/discover")
            .match_header("mcp-session-id", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_header("mcp-session-id", "stale-modern-session")
            .with_body(
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found"}}"#,
            )
            .expect(1)
            .create_async()
            .await;
        let initialize = server
            .mock("POST", "/")
            .match_header("mcp-session-id", mockito::Matcher::Missing)
            .match_body(mockito::Matcher::PartialJson(json!({"method": "initialize"})))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_header("mcp-session-id", "legacy-session-7")
            .with_body(r#"{"jsonrpc":"2.0","id":2,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"legacy","version":"1"}}}"#)
            .expect(1)
            .create_async()
            .await;
        let initialized = server
            .mock("POST", "/")
            .match_header("mcp-session-id", "legacy-session-7")
            .match_body(mockito::Matcher::PartialJson(
                json!({"method": "notifications/initialized"}),
            ))
            .with_status(202)
            .expect(1)
            .create_async()
            .await;
        let list = server
            .mock("POST", "/")
            .match_header("mcp-session-id", "legacy-session-7")
            .match_header("mcp-protocol-version", "2025-11-25")
            .match_body(mockito::Matcher::PartialJson(json!({"method": "tools/list"})))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":3,"result":{"tools":[{"name":"legacy_tool","inputSchema":{"type":"object"}}]}}"#)
            .expect(1)
            .create_async()
            .await;
        let delete = server
            .mock("DELETE", "/")
            .match_header("mcp-session-id", "legacy-session-7")
            .with_status(204)
            .expect(1)
            .create_async()
            .await;

        let mut transport =
            McpHttpTransport::embedded(server.url(), None, Duration::from_secs(5)).unwrap();
        let init = transport.initialize_embedded().await.unwrap();
        assert_eq!(init.protocolVersion, "2025-11-25");
        let tools = transport.list_tools().await.unwrap();
        assert_eq!(tools[0].name, "legacy_tool");
        transport.close_embedded().await.unwrap();

        discover.assert_async().await;
        initialize.assert_async().await;
        initialized.assert_async().await;
        list.assert_async().await;
        delete.assert_async().await;
    }

    #[tokio::test]
    async fn modern_subscription_listen_uses_request_scoped_sse() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/")
            .match_header("mcp-protocol-version", MCP_MODERN_PROTOCOL_VERSION)
            .match_header("mcp-method", "subscriptions/listen")
            .match_body(mockito::Matcher::PartialJson(json!({
                "id": 1,
                "method": "subscriptions/listen",
                "params": {
                    "notifications": {
                        "toolsListChanged": true,
                        "resourceSubscriptions": ["file:///tmp/example"]
                    },
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": MCP_MODERN_PROTOCOL_VERSION
                    }
                }
            })))
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(
                "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/subscriptions/acknowledged\",\"params\":{\"notifications\":{\"toolsListChanged\":true,\"resourceSubscriptions\":[\"file:///tmp/example\"]},\"_meta\":{\"io.modelcontextprotocol/subscriptionId\":1}}}\n\n",
            )
            .expect(1)
            .create_async()
            .await;

        let transport = McpHttpTransport::with_auth_timeout_and_era(
            server.url(),
            None,
            Duration::from_secs(5),
            McpProtocolEra::Modern,
        )
        .unwrap();
        let request_id = transport
            .start_subscription(SubscriptionFilter {
                toolsListChanged: Some(true),
                resourceSubscriptions: Some(vec!["file:///tmp/example".to_string()]),
                ..SubscriptionFilter::default()
            })
            .await
            .unwrap();

        assert_eq!(request_id, RequestId::Number(1));
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn modern_tool_call_keeps_mrtr_controls_out_of_arguments() {
        let mut server = mockito::Server::new_async().await;
        let list = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"execute","inputSchema":{"type":"object"}}]}}"#)
            .expect(1)
            .create_async()
            .await;
        let call = server
            .mock("POST", "/")
            .match_body(mockito::Matcher::PartialJson(json!({
                "method": "tools/call",
                "params": {
                    "name": "execute",
                    "arguments": {"query": "rust"},
                    "inputResponses": {
                        "request-1": {"action": "accept"}
                    },
                    "requestState": "opaque-state",
                    "_meta": {
                        "io.modelcontextprotocol/clientCapabilities": {
                            "elicitation": {}
                        }
                    }
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":2,"result":{"resultType":"input_required","inputRequests":{"request-2":{"method":"elicitation/create"}},"requestState":"next-opaque"}}"#)
            .expect(1)
            .create_async()
            .await;

        let transport = McpHttpTransport::with_auth_timeout_and_era(
            server.url(),
            None,
            Duration::from_secs(5),
            McpProtocolEra::Modern,
        )
        .unwrap();
        let result = transport
            .call_tool_with_options(
                "execute",
                Some(json!({"query": "rust"})),
                &McpExecutionOptions {
                    capabilities: Some(json!({"elicitation": {}})),
                    continuation: Some(json!({
                        "inputResponses": {
                            "request-1": {"action": "accept"}
                        },
                        "requestState": "opaque-state"
                    })),
                },
            )
            .await
            .unwrap();

        assert_eq!(result.resultType, "input_required");
        assert_eq!(result.requestState.as_deref(), Some("next-opaque"));
        list.assert_async().await;
        call.assert_async().await;
    }

    #[tokio::test]
    async fn modern_tool_call_sends_validated_custom_header() {
        let mut server = mockito::Server::new_async().await;
        let list = server
            .mock("POST", "/")
            .match_header("mcp-method", "tools/list")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"execute","inputSchema":{"type":"object","properties":{"region":{"type":"string","x-mcp-header":"Region"}}}}]}}"#)
            .expect(1)
            .create_async()
            .await;
        let call = server
            .mock("POST", "/")
            .match_header("mcp-method", "tools/call")
            .match_header("mcp-name", "execute")
            .match_header("mcp-param-region", "=?base64?SGVsbG8sIOS4lueVjA==?=")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":2,"result":{"resultType":"complete","content":[{"type":"text","text":"ok"}]}}"#)
            .expect(1)
            .create_async()
            .await;

        let transport = McpHttpTransport::with_auth_timeout_and_era(
            server.url(),
            None,
            Duration::from_secs(5),
            McpProtocolEra::Modern,
        )
        .unwrap();
        let result = transport
            .call_tool("execute", Some(json!({"region": "Hello, 世界"})))
            .await
            .unwrap();
        assert_eq!(result.content[0].as_value()["text"], "ok");
        list.assert_async().await;
        call.assert_async().await;
    }

    #[tokio::test]
    async fn modern_probe_uses_discover_metadata_and_headers() {
        let mut server = mockito::Server::new_async().await;
        let discover = server
            .mock("POST", "/")
            .match_header("mcp-protocol-version", MCP_MODERN_PROTOCOL_VERSION)
            .match_header("mcp-method", "server/discover")
            .match_body(mockito::Matcher::PartialJson(json!({
                "method": "server/discover",
                "params": {
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": MCP_MODERN_PROTOCOL_VERSION
                    }
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}}"#)
            .expect(1)
            .create_async()
            .await;

        let result = McpHttpTransport::probe_initialize_with_reason(&server.url(), None)
            .await
            .unwrap();
        assert_eq!(
            result,
            ProbeInitializeOutcome::Success(McpHttpMode::ModernStreamableHttp)
        );
        discover.assert_async().await;
    }

    #[tokio::test]
    async fn header_mismatch_refreshes_catalog_and_retries_once() {
        let mut server = mockito::Server::new_async().await;
        let initial_list = server
            .mock("POST", "/")
            .match_header("mcp-method", "tools/list")
            .match_body(mockito::Matcher::PartialJson(json!({"id": 1})))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"execute","inputSchema":{"type":"object","properties":{"region":{"type":"string"}}}}]}}"#)
            .expect(1)
            .create_async()
            .await;
        let mismatch = server
            .mock("POST", "/")
            .match_header("mcp-method", "tools/call")
            .match_header("mcp-param-region", mockito::Matcher::Missing)
            .match_body(mockito::Matcher::PartialJson(json!({"id": 2})))
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32020,"message":"Header mismatch"}}"#,
            )
            .expect(1)
            .create_async()
            .await;
        let refreshed_list = server
            .mock("POST", "/")
            .match_header("mcp-method", "tools/list")
            .match_body(mockito::Matcher::PartialJson(json!({"id": 3})))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":3,"result":{"tools":[{"name":"execute","inputSchema":{"type":"object","properties":{"region":{"type":"string","x-mcp-header":"Region"}}}}]}}"#)
            .expect(1)
            .create_async()
            .await;
        let retry = server
            .mock("POST", "/")
            .match_header("mcp-method", "tools/call")
            .match_header("mcp-param-region", "us-west1")
            .match_body(mockito::Matcher::PartialJson(json!({"id": 4})))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":4,"result":{"resultType":"complete","content":[{"type":"text","text":"ok"}]}}"#)
            .expect(1)
            .create_async()
            .await;

        let transport = McpHttpTransport::with_auth_timeout_and_era(
            server.url(),
            None,
            Duration::from_secs(5),
            McpProtocolEra::Modern,
        )
        .unwrap();
        let result = transport
            .call_tool("execute", Some(json!({"region": "us-west1"})))
            .await
            .unwrap();
        assert_eq!(result.content[0].as_value()["text"], "ok");
        initial_list.assert_async().await;
        mismatch.assert_async().await;
        refreshed_list.assert_async().await;
        retry.assert_async().await;
    }

    #[test]
    fn new_with_unsupported_scheme_fails() {
        let transport = McpHttpTransport::new("ftp://example.com/mcp".to_string());
        assert!(transport.is_err());
        let err_msg = transport.unwrap_err().to_string();
        assert!(err_msg.contains("only supports http:// and https://"));
    }

    #[test]
    fn new_with_file_scheme_fails() {
        let transport = McpHttpTransport::new("file:///path/to/file".to_string());
        assert!(transport.is_err());
        let err_msg = transport.unwrap_err().to_string();
        assert!(err_msg.contains("only supports http:// and https://"));
    }

    #[test]
    fn new_with_ws_scheme_fails() {
        let transport = McpHttpTransport::new("ws://localhost:3000/mcp".to_string());
        assert!(transport.is_err());
        let err_msg = transport.unwrap_err().to_string();
        assert!(err_msg.contains("only supports http:// and https://"));
    }

    #[test]
    fn with_auth_succeeds() {
        let profile = Profile::new("test-key".to_string(), AuthType::Bearer);
        let transport =
            McpHttpTransport::with_auth("https://example.com/mcp".to_string(), Some(profile));
        assert!(transport.is_ok());
    }

    #[test]
    fn with_auth_none_succeeds() {
        let transport = McpHttpTransport::with_auth("https://example.com/mcp".to_string(), None);
        assert!(transport.is_ok());
    }

    // ===== SSE Parsing Tests =====

    #[test]
    fn parse_sse_jsonrpc_response() {
        let sse = r#"event: message
data: {"jsonrpc":"2.0","id":1,"result":{"tools":[]}}

"#;

        let response =
            McpHttpTransport::parse_jsonrpc_response(Some("text/event-stream"), sse).unwrap();
        assert_eq!(response.jsonrpc, "2.0");
        assert!(response.result.is_some());
    }

    #[test]
    fn parse_sse_with_multiple_events_returns_first_valid() {
        let sse = r#"data: invalid
data: {"jsonrpc":"2.0","id":1,"result":{"status":"ok"}}
data: {"jsonrpc":"2.0","id":2,"result":{"other":"data"}}
"#;

        let response =
            McpHttpTransport::parse_jsonrpc_response(Some("text/event-stream"), sse).unwrap();
        assert_eq!(response.jsonrpc, "2.0");
        assert_eq!(response.id, RequestId::Number(1));
    }

    #[test]
    fn parse_sse_with_empty_data_lines_skips_them() {
        let sse = r#"data:

data:
data: {"jsonrpc":"2.0","id":1,"result":{}}
"#;

        let response =
            McpHttpTransport::parse_jsonrpc_response(Some("text/event-stream"), sse).unwrap();
        assert_eq!(response.jsonrpc, "2.0");
    }

    #[test]
    fn parse_sse_with_done_marker_skips_it() {
        let sse = r#"data: [DONE]
data: {"jsonrpc":"2.0","id":1,"result":{}}
"#;

        let response =
            McpHttpTransport::parse_jsonrpc_response(Some("text/event-stream"), sse).unwrap();
        assert_eq!(response.jsonrpc, "2.0");
    }

    #[test]
    fn parse_sse_with_whitespace_in_data_strips_it() {
        let sse = r#"data:  {"jsonrpc":"2.0","id":1,"result":{}}
"#;

        let response =
            McpHttpTransport::parse_jsonrpc_response(Some("text/event-stream"), sse).unwrap();
        assert_eq!(response.jsonrpc, "2.0");
    }

    #[test]
    fn parse_sse_with_error_response() {
        let sse = r#"data: {"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found"}}
"#;

        let response =
            McpHttpTransport::parse_jsonrpc_response(Some("text/event-stream"), sse).unwrap();
        assert_eq!(response.jsonrpc, "2.0");
        assert!(response.error.is_some());
        assert_eq!(response.error.unwrap().code, -32601);
    }

    #[test]
    fn parse_sse_with_no_valid_data_fails() {
        let sse = r#"data: [DONE]
data: invalid json
"#;

        let result = McpHttpTransport::parse_jsonrpc_response(Some("text/event-stream"), sse);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("No JSON-RPC payload found"));
    }

    #[test]
    fn parse_sse_case_insensitive_content_type() {
        let sse = r#"data: {"jsonrpc":"2.0","id":1,"result":{}}
"#;

        let response =
            McpHttpTransport::parse_jsonrpc_response(Some("TEXT/EVENT-STREAM"), sse).unwrap();
        assert_eq!(response.jsonrpc, "2.0");
    }

    #[test]
    fn parse_sse_with_mixed_case_content_type() {
        let sse = r#"data: {"jsonrpc":"2.0","id":1,"result":{}}
"#;

        let response =
            McpHttpTransport::parse_jsonrpc_response(Some("Text/Event-Stream"), sse).unwrap();
        assert_eq!(response.jsonrpc, "2.0");
    }

    // ===== JSON Response Parsing Tests =====

    #[test]
    fn parse_json_response_with_content_type() {
        let json = r#"{"jsonrpc":"2.0","id":1,"result":{"status":"ok"}}"#;

        let response =
            McpHttpTransport::parse_jsonrpc_response(Some("application/json"), json).unwrap();
        assert_eq!(response.jsonrpc, "2.0");
        assert!(response.result.is_some());
    }

    #[test]
    fn parse_json_response_without_content_type() {
        let json = r#"{"jsonrpc":"2.0","id":1,"result":{"status":"ok"}}"#;

        let response = McpHttpTransport::parse_jsonrpc_response(None, json).unwrap();
        assert_eq!(response.jsonrpc, "2.0");
    }

    #[test]
    fn parse_json_response_falls_back_to_sse() {
        // If JSON parsing fails, should try SSE
        let sse = r#"data: {"jsonrpc":"2.0","id":1,"result":{}}
"#;

        let response =
            McpHttpTransport::parse_jsonrpc_response(Some("application/json"), sse).unwrap();
        assert_eq!(response.jsonrpc, "2.0");
    }

    #[test]
    fn parse_invalid_json_response_fails() {
        let invalid = "not json at all";

        let result = McpHttpTransport::parse_jsonrpc_response(Some("application/json"), invalid);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("neither JSON-RPC JSON nor JSON-RPC SSE"));
    }

    #[test]
    fn parse_json_with_error_field() {
        let json = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32700,"message":"Parse error"}}"#;

        let response =
            McpHttpTransport::parse_jsonrpc_response(Some("application/json"), json).unwrap();
        assert_eq!(response.jsonrpc, "2.0");
        assert!(response.error.is_some());
        assert_eq!(response.error.as_ref().unwrap().code, -32700);
    }

    #[test]
    fn parse_json_without_result_or_error() {
        let json = r#"{"jsonrpc":"2.0","id":1}"#;

        let response =
            McpHttpTransport::parse_jsonrpc_response(Some("application/json"), json).unwrap();
        assert_eq!(response.jsonrpc, "2.0");
        assert!(response.result.is_none());
        assert!(response.error.is_none());
    }

    // ===== Request ID Tests =====

    #[tokio::test]
    async fn request_id_increments_with_each_request() {
        let mut server = mockito::Server::new_async().await;

        let mock1 = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
            .create_async()
            .await;

        let mock2 = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":2,"result":{}}"#)
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        transport.send_request("test1", None).await.unwrap();
        transport.send_request("test2", None).await.unwrap();

        mock1.assert_async().await;
        mock2.assert_async().await;
    }

    #[tokio::test]
    async fn request_id_starts_at_1() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        transport.send_request("test", None).await.unwrap();
    }

    // ===== Error Handling Tests =====

    #[tokio::test]
    async fn http_error_status_returns_error() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(500)
            .with_body("Internal Server Error")
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.send_request("test", None).await;
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("HTTP error"));
        assert!(err_msg.contains("500"));
    }

    #[tokio::test]
    async fn http_404_status_returns_error() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(404)
            .with_body("Not Found")
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.send_request("test", None).await;
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("404"));
    }

    #[tokio::test]
    async fn http_401_without_oauth_signal_returns_generic_http_error() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(401)
            .with_body("Unauthorized")
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.send_request("test", None).await;
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("HTTP error"));
        assert!(!err_msg.contains("OAuth required"));
    }

    #[tokio::test]
    async fn jsonrpc_error_field_returns_error() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found"}}"#,
            )
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.send_request("unknown_method", None).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        let structured = err
            .downcast_ref::<StructuredError>()
            .expect("expected structured error");
        assert_eq!(structured.code, "EXECUTION_FAILED");
        assert_eq!(structured.message, "Method not found");
        assert_eq!(
            structured
                .details
                .as_ref()
                .and_then(|v| v.get("jsonrpc_code")),
            Some(&json!(-32601))
        );
    }

    #[tokio::test]
    async fn missing_result_field_returns_error() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1}"#)
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.send_request("test", None).await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("missing result field"));
    }

    #[tokio::test]
    async fn invalid_response_body_returns_error() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body("invalid json{{{")
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.send_request("test", None).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn network_failure_returns_error() {
        // Use an invalid URL to simulate network failure
        let transport =
            McpHttpTransport::new("http://localhost:59999/nonexistent".to_string()).unwrap();

        let result = transport.send_request("test", None).await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("HTTP")
                || err.contains("http")
                || err.contains("request")
                || err.contains("connect"),
            "unexpected error message: {err}"
        );
    }

    // ===== Initialize Tests =====

    #[tokio::test]
    async fn initialize_with_valid_response_succeeds() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "protocolVersion":"2024-11-05",
                    "capabilities":{
                        "tools":{}
                    },
                    "serverInfo":{
                        "name":"test-server",
                        "version":"1.0.0"
                    }
                }
            }"#,
            )
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.initialize().await;
        assert!(result.is_ok());
        let init_result = result.unwrap();
        assert_eq!(init_result.protocolVersion, "2024-11-05");
        assert_eq!(init_result.serverInfo.unwrap().name, "test-server");
    }

    #[tokio::test]
    async fn initialize_with_sse_response_succeeds() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(r#"data: {"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"test-server","version":"1.0.0"}}}
"#)
            .create_async().await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.initialize().await;
        assert!(result.is_ok());
        let init_result = result.unwrap();
        assert_eq!(init_result.protocolVersion, "2024-11-05");
    }

    #[tokio::test]
    async fn initialize_with_error_response_fails() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "error":{
                    "code":-32600,
                    "message":"Invalid Request"
                }
            }"#,
            )
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.initialize().await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn initialize_with_invalid_result_fails() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "invalid":"data"
                }
            }"#,
            )
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.initialize().await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Failed to parse initialize result"));
    }

    // ===== Tool Listing Tests =====

    #[tokio::test]
    async fn list_tools_with_empty_list_succeeds() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "tools":[]
                }
            }"#,
            )
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.list_tools().await;
        assert!(result.is_ok());
        let tools = result.unwrap();
        assert_eq!(tools.len(), 0);
    }

    #[tokio::test]
    async fn list_tools_with_multiple_tools_succeeds() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "tools":[
                        {
                            "name":"tool1",
                            "description":"First tool",
                            "inputSchema":{"type":"object"}
                        },
                        {
                            "name":"tool2",
                            "description":"Second tool",
                            "inputSchema":{"type":"object"}
                        }
                    ]
                }
            }"#,
            )
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.list_tools().await;
        assert!(result.is_ok());
        let tools = result.unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].name, "tool1");
        assert_eq!(tools[1].name, "tool2");
    }

    #[tokio::test]
    async fn list_tools_catalog_paginates_and_aggregates_metadata() {
        let mut server = mockito::Server::new_async().await;

        let page1 = server
            .mock("POST", "/")
            .match_body(mockito::Matcher::PartialJson(serde_json::json!({
                "id": 1,
                "method": "tools/list"
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "tools":[{"name":"tool1","description":"First tool","inputSchema":{"type":"object"}}],
                    "nextCursor":"cursor-2",
                    "ttlMs":30,
                    "cacheScope":"public"
                }
            }"#,
            )
            .expect(1)
            .create_async()
            .await;
        let page2 = server
            .mock("POST", "/")
            .match_body(mockito::Matcher::PartialJson(serde_json::json!({
                "id": 2,
                "method": "tools/list",
                "params": { "cursor": "cursor-2" }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":2,
                "result":{
                    "tools":[{"name":"tool2","description":"Second tool","inputSchema":{"type":"object"}}],
                    "ttlMs":10,
                    "cacheScope":"private"
                }
            }"#,
            )
            .expect(1)
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let catalog = transport.list_tools_catalog().await.unwrap();
        assert_eq!(catalog.items.len(), 2);
        assert_eq!(catalog.items[0].name, "tool1");
        assert_eq!(catalog.items[1].name, "tool2");
        assert_eq!(catalog.metadata.ttlMs, Some(10));
        assert_eq!(catalog.metadata.cacheScope.as_deref(), Some("private"));
        assert_eq!(catalog.metadata.pageCount, 2);
        assert_eq!(catalog.metadata.itemCount, 2);
        page1.assert_async().await;
        page2.assert_async().await;
    }

    #[tokio::test]
    async fn list_tools_with_sse_response_succeeds() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(r#"data: {"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"tool1","description":"Tool 1"}]}}
"#)
            .create_async().await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.list_tools().await;
        assert!(result.is_ok());
        let tools = result.unwrap();
        assert_eq!(tools.len(), 1);
    }

    // ===== Tool Call Tests =====

    #[tokio::test]
    async fn call_tool_with_no_arguments_succeeds() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "content":[
                        {
                            "type":"text",
                            "text":"Tool result"
                        }
                    ]
                }
            }"#,
            )
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.call_tool("test_tool", None).await;
        assert!(result.is_ok());
        let tool_result = result.unwrap();
        assert_eq!(tool_result.content.len(), 1);
    }

    #[tokio::test]
    async fn call_tool_with_arguments_succeeds() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "content":[
                        {
                            "type":"text",
                            "text":"Success"
                        }
                    ]
                }
            }"#,
            )
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let args = serde_json::json!({"param1": "value1"});
        let result = transport.call_tool("test_tool", Some(args)).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn call_tool_with_error_response_fails() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "error":{
                    "code":-32602,
                    "message":"Invalid params"
                }
            }"#,
            )
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.call_tool("test_tool", None).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Invalid params"));
    }

    #[tokio::test]
    async fn call_tool_returns_error_flag() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "content":[],
                    "isError":true
                }
            }"#,
            )
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.call_tool("test_tool", None).await;
        assert!(result.is_ok());
        let tool_result = result.unwrap();
        assert_eq!(tool_result.isError, Some(true));
    }

    #[tokio::test]
    async fn call_tool_parses_structured_content() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "content":[{"type":"text","text":"ok"}],
                    "structuredContent":{"status":"ok","count":1}
                }
            }"#,
            )
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.call_tool("test_tool", None).await;
        assert!(result.is_ok());
        let tool_result = result.unwrap();
        assert_eq!(
            tool_result.structuredContent,
            Some(serde_json::json!({"status":"ok","count":1}))
        );
    }

    // ===== Resource Tests =====

    #[tokio::test]
    async fn list_resources_succeeds() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "resources":[
                        {
                            "uri":"file:///test.txt",
                            "name":"test",
                            "description":"Test resource"
                        }
                    ]
                }
            }"#,
            )
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.list_resources().await;
        assert!(result.is_ok());
        let resources = result.unwrap();
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0].name, "test");
    }

    #[tokio::test]
    async fn list_resources_detects_cursor_cycle() {
        let mut server = mockito::Server::new_async().await;

        let page1 = server
            .mock("POST", "/")
            .match_body(mockito::Matcher::PartialJson(serde_json::json!({
                "id": 1,
                "method": "resources/list"
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "resources":[{"uri":"file:///r1","name":"r1","description":"R1"}],
                    "nextCursor":"loop"
                }
            }"#,
            )
            .expect(1)
            .create_async()
            .await;
        let page2 = server
            .mock("POST", "/")
            .match_body(mockito::Matcher::PartialJson(serde_json::json!({
                "id": 2,
                "method": "resources/list",
                "params": { "cursor": "loop" }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":2,
                "result":{
                    "resources":[{"uri":"file:///r2","name":"r2","description":"R2"}],
                    "nextCursor":"loop"
                }
            }"#,
            )
            .expect(1)
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let err = transport.list_resources().await.unwrap_err();
        assert!(err.to_string().contains("cursor cycle"));
        page1.assert_async().await;
        page2.assert_async().await;
    }

    #[tokio::test]
    async fn read_resource_succeeds() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "contents":[{
                        "uri":"file:///test.txt",
                        "text":"Resource content"
                    }]
                }
            }"#,
            )
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.read_resource("file:///test.txt").await;
        assert!(result.is_ok());
        let resource = result.unwrap();
        assert_eq!(resource.text, Some("Resource content".to_string()));
    }

    #[tokio::test]
    async fn read_resource_accepts_legacy_single_object_shape() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "uri":"file:///test.txt",
                    "text":"Resource content"
                }
            }"#,
            )
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.read_resource("file:///test.txt").await;
        assert!(result.is_ok());
        let resource = result.unwrap();
        assert_eq!(resource.text, Some("Resource content".to_string()));
    }

    // ===== Prompt Tests =====

    #[tokio::test]
    async fn list_prompts_succeeds() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "prompts":[
                        {
                            "name":"prompt1",
                            "description":"Test prompt"
                        }
                    ]
                }
            }"#,
            )
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.list_prompts().await;
        assert!(result.is_ok());
        let prompts = result.unwrap();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].name, "prompt1");
    }

    #[tokio::test]
    async fn list_prompts_enforces_item_limit() {
        let mut server = mockito::Server::new_async().await;
        let first_page_prompts: Vec<_> = (0..MCP_LIST_MAX_ITEMS)
            .map(|idx| {
                serde_json::json!({
                    "name": format!("prompt-{idx}"),
                    "description": "prompt"
                })
            })
            .collect();
        let first_page_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "prompts": first_page_prompts,
                "nextCursor": "cursor-2"
            }
        })
        .to_string();

        let page1 = server
            .mock("POST", "/")
            .match_body(mockito::Matcher::PartialJson(serde_json::json!({
                "id": 1,
                "method": "prompts/list"
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(first_page_body)
            .expect(1)
            .create_async()
            .await;
        let page2 = server
            .mock("POST", "/")
            .match_body(mockito::Matcher::PartialJson(serde_json::json!({
                "id": 2,
                "method": "prompts/list",
                "params": { "cursor": "cursor-2" }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":2,
                "result":{
                    "prompts":[{"name":"overflow","description":"overflow"}]
                }
            }"#,
            )
            .expect(1)
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let err = transport.list_prompts().await.unwrap_err();
        assert!(err.to_string().contains("maximum of 10000 items"));
        page1.assert_async().await;
        page2.assert_async().await;
    }

    #[tokio::test]
    async fn get_prompt_succeeds() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "description":"Prompt description",
                    "messages":[
                        {
                            "role":"user",
                            "content":"Hello"
                        }
                    ]
                }
            }"#,
            )
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.get_prompt("prompt1", None).await;
        assert!(result.is_ok());
        let prompt_result = result.unwrap();
        assert_eq!(prompt_result.messages.len(), 1);
    }

    // ===== Probe Tests =====

    #[tokio::test]
    async fn probe_initialize_with_valid_server_returns_true() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "protocolVersion":"2024-11-05",
                    "capabilities":{},
                    "serverInfo":{
                        "name":"test",
                        "version":"1.0"
                    }
                }
            }"#,
            )
            .create_async()
            .await;

        let result = McpHttpTransport::probe_initialize(&server.url(), None).await;
        assert!(result.is_ok());
        assert!(result.unwrap());
    }

    #[tokio::test]
    async fn probe_initialize_with_invalid_response_returns_false() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "result":{
                    "invalid":"data"
                }
            }"#,
            )
            .create_async()
            .await;

        let result = McpHttpTransport::probe_initialize(&server.url(), None).await;
        assert!(result.is_ok());
        assert!(!result.unwrap());
    }

    #[tokio::test]
    async fn probe_initialize_with_network_error_returns_false() {
        let result =
            McpHttpTransport::probe_initialize("http://localhost:59999/nonexistent", None).await;
        assert!(result.is_ok());
        assert!(!result.unwrap());
    }

    #[tokio::test]
    async fn probe_initialize_with_http_error_returns_false() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(500)
            .with_body("Internal Server Error")
            .create_async()
            .await;

        let result = McpHttpTransport::probe_initialize(&server.url(), None).await;
        assert!(result.is_ok());
        assert!(!result.unwrap());
    }

    #[tokio::test]
    async fn probe_initialize_with_jsonrpc_error_returns_false() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "jsonrpc":"2.0",
                "id":1,
                "error":{
                    "code":-32600,
                    "message":"Invalid Request"
                }
            }"#,
            )
            .create_async()
            .await;

        let result = McpHttpTransport::probe_initialize(&server.url(), None).await;
        assert!(result.is_ok());
        assert!(!result.unwrap());
    }

    #[tokio::test]
    async fn probe_initialize_with_api_key_query_param() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .match_query(mockito::Matcher::UrlEncoded(
                "apiKey".into(),
                "test-key".into(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"mock","version":"1.0.0"}}}"#,
            )
            .create_async()
            .await;

        let mut profile = Profile::new("test-key".to_string(), AuthType::ApiKey);
        profile.auth_query_params = Some(vec![crate::profile::AuthQueryParam::new(
            "apiKey",
            "{{secret}}",
        )
        .unwrap()]);

        let result = McpHttpTransport::probe_initialize(&server.url(), Some(profile)).await;

        assert!(result.is_ok());
        assert!(result.unwrap());
    }

    #[tokio::test]
    async fn probe_initialize_with_sse_response_returns_true() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(r#"data: {"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"test","version":"1.0"}}}
"#)
            .create_async().await;

        let result = McpHttpTransport::probe_initialize(&server.url(), None).await;
        assert!(result.is_ok());
        assert!(result.unwrap());
    }

    #[tokio::test]
    async fn probe_initialize_with_legacy_sse_bootstrap_returns_legacy_mode() {
        let server = spawn_legacy_sse_test_server().await;

        let result = McpHttpTransport::probe_initialize_with_reason(
            &format!("{}/sse", server.base_url),
            None,
        )
        .await
        .unwrap();

        assert_eq!(
            result,
            ProbeInitializeOutcome::Success(McpHttpMode::LegacySse)
        );
    }

    #[tokio::test]
    async fn legacy_sse_transport_supports_initialize_list_and_call() {
        let server = spawn_legacy_sse_test_server().await;
        let transport =
            LegacySseTransport::with_auth(format!("{}/sse", server.base_url), None).unwrap();

        let init = transport.initialize().await.unwrap();
        assert_eq!(
            init.serverInfo.as_ref().map(|info| info.name.as_str()),
            Some("legacy-test")
        );

        let tools = transport.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "legacy_tool");

        let result = transport.call_tool("legacy_tool", None).await.unwrap();
        assert_eq!(result.content.len(), 1);
        assert_eq!(result.content[0].content_type(), Some("text"));
        assert_eq!(result.content[0].as_value()["text"], "legacy-ok");
    }

    #[tokio::test]
    async fn legacy_sse_transport_preserves_jsonrpc_error_details() {
        let server = spawn_legacy_sse_test_server().await;
        let transport =
            LegacySseTransport::with_auth(format!("{}/sse", server.base_url), None).unwrap();

        transport.initialize().await.unwrap();

        let err = transport
            .send_request("unknown_method", None)
            .await
            .unwrap_err();
        let structured = err
            .downcast_ref::<StructuredError>()
            .expect("expected structured error");
        assert_eq!(structured.code, "EXECUTION_FAILED");
        assert_eq!(structured.message, "unknown method: unknown_method");
        assert_eq!(
            structured
                .details
                .as_ref()
                .and_then(|v| v.get("jsonrpc_code")),
            Some(&json!(-32601))
        );
    }

    // ===== Authentication Tests =====

    #[tokio::test]
    async fn send_request_with_bearer_auth_includes_header() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .match_header(
                "authorization",
                mockito::Matcher::Regex("Bearer .*".to_string()),
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
            .create_async()
            .await;

        let profile = Profile::new("test-token".to_string(), AuthType::Bearer);
        let transport = McpHttpTransport::with_auth(server.url(), Some(profile)).unwrap();

        let result = transport.send_request("test", None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn send_request_with_api_key_includes_header() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .match_header("x-api-key", mockito::Matcher::Exact("test-key".to_string()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
            .create_async()
            .await;

        let profile = Profile::new("test-key".to_string(), AuthType::ApiKey);
        let transport = McpHttpTransport::with_auth(server.url(), Some(profile)).unwrap();

        let result = transport.send_request("test", None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn send_request_with_api_key_custom_header_template() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .match_header(
                "ok-access-key",
                mockito::Matcher::Exact("test-key".to_string()),
            )
            .match_header("x-client", mockito::Matcher::Exact("uxc".to_string()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
            .create_async()
            .await;

        let mut profile = Profile::new("test-key".to_string(), AuthType::ApiKey);
        profile.auth_headers = Some(vec![
            crate::profile::AuthHeader::new("ok-access-key", "{{secret}}").unwrap(),
            crate::profile::AuthHeader::new("x-client", "uxc").unwrap(),
        ]);
        let transport = McpHttpTransport::with_auth(server.url(), Some(profile)).unwrap();

        let result = transport.send_request("test", None).await;
        assert!(result.is_ok());
    }

    /// Stub auth handle: "refreshes" by swapping the access token and records
    /// persistence calls so tests can assert the injected-handle flow without
    /// touching any host credential store.
    #[derive(Debug, Default)]
    struct RecordingAuthHandle {
        persisted: StdMutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl HttpAuthHandle for RecordingAuthHandle {
        fn supports_refresh_retry(&self, profile: Option<&Profile>) -> bool {
            profile.is_some_and(|profile| profile.oauth.is_some())
        }

        async fn refresh_effective_auth_profile(
            &self,
            profile: &mut Profile,
            _client: &reqwest::Client,
            _force: bool,
            _oauth_skew_seconds: i64,
            _endpoint_hint: Option<&str>,
        ) -> Result<bool> {
            if let Some(oauth) = profile.oauth.as_mut() {
                oauth.access_token = Some("new-token".to_string());
                return Ok(true);
            }
            Ok(false)
        }

        async fn persist_profile_update(&self, profile: &Profile) -> Result<()> {
            let token = profile
                .oauth
                .as_ref()
                .and_then(|oauth| oauth.access_token.clone())
                .unwrap_or_default();
            self.persisted.lock().unwrap().push(token);
            Ok(())
        }
    }

    #[tokio::test]
    async fn send_request_with_api_key_query_param() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .match_query(mockito::Matcher::UrlEncoded(
                "apiKey".into(),
                "test-key".into(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
            .create_async()
            .await;

        let mut profile = Profile::new("test-key".to_string(), AuthType::ApiKey);
        profile.auth_query_params = Some(vec![crate::profile::AuthQueryParam::new(
            "apiKey",
            "{{secret}}",
        )
        .unwrap()]);
        let transport = McpHttpTransport::with_auth(server.url(), Some(profile)).unwrap();

        let result = transport.send_request("test", None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn oauth_401_refresh_retry_uses_injected_auth_handle() {
        let mut server = mockito::Server::new_async().await;

        let mut persisted = Profile::new(String::new(), AuthType::OAuth);
        persisted.oauth = Some(OAuthProfile {
            refresh_token: Some("refresh-1".to_string()),
            access_token: Some("old-token".to_string()),
            token_type: Some("Bearer".to_string()),
            expires_at: Some(now_unix() + 600),
            oauth_flow: Some(OAuthFlow::DeviceCode),
            ..Default::default()
        });

        let _first_request = server
            .mock("POST", "/")
            .match_header("authorization", "Bearer old-token")
            .with_status(401)
            .with_header(
                "www-authenticate",
                r#"Bearer resource_metadata="https://example.com/.well-known/oauth-protected-resource""#,
            )
            .with_body("Unauthorized")
            .create_async()
            .await;

        let _retry_request = server
            .mock("POST", "/")
            .match_header("authorization", "Bearer new-token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#)
            .create_async()
            .await;

        let mut runtime_profile = persisted;
        runtime_profile.name = Some("oauth".to_string());
        let handle = std::sync::Arc::new(RecordingAuthHandle::default());
        let transport = McpHttpTransport::with_auth_handle(
            server.url(),
            Some(runtime_profile),
            std::time::Duration::from_secs(30),
            handle.clone(),
        )
        .unwrap();
        let result = transport.send_request("test", None).await;
        assert!(result.is_ok());

        let persisted_tokens = handle.persisted.lock().unwrap().clone();
        assert_eq!(
            persisted_tokens.last().map(String::as_str),
            Some("new-token")
        );
    }

    // ===== Content Type Tests =====

    #[test]
    fn parse_response_with_charset_in_content_type() {
        let json = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;

        let response =
            McpHttpTransport::parse_jsonrpc_response(Some("application/json; charset=utf-8"), json)
                .unwrap();
        assert_eq!(response.jsonrpc, "2.0");
    }

    #[test]
    fn parse_sse_with_charset_in_content_type() {
        let sse = r#"data: {"jsonrpc":"2.0","id":1,"result":{}}
"#;

        let response =
            McpHttpTransport::parse_jsonrpc_response(Some("text/event-stream; charset=utf-8"), sse)
                .unwrap();
        assert_eq!(response.jsonrpc, "2.0");
    }

    // ===== Edge Cases =====

    #[test]
    fn parse_sse_with_only_done_markers_fails() {
        let sse = r#"data: [DONE]
data: [DONE]
"#;

        let result = McpHttpTransport::parse_jsonrpc_response(Some("text/event-stream"), sse);
        assert!(result.is_err());
    }

    #[test]
    fn parse_sse_with_malformed_json_skips_to_next() {
        let sse = r#"data: invalid json
data: {"jsonrpc":"2.0","id":1,"result":{}}
"#;

        let response =
            McpHttpTransport::parse_jsonrpc_response(Some("text/event-stream"), sse).unwrap();
        assert_eq!(response.jsonrpc, "2.0");
    }

    #[test]
    fn drain_sse_events_ignores_comments_and_retry_fields() {
        let mut buffer = r#": keepalive
retry: 1000
event: endpoint
data: /messages?sessionId=test

"#
        .to_string();

        let events = LegacySseTransport::drain_sse_events(&mut buffer).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, "endpoint");
        assert_eq!(events[0].data, "/messages?sessionId=test");
        assert!(buffer.is_empty());
    }

    #[tokio::test]
    async fn send_request_with_empty_params_succeeds() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"status":"ok"}}"#)
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let result = transport.send_request("test", None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn send_request_with_complex_params_succeeds() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"status":"ok"}}"#)
            .create_async()
            .await;

        let transport = McpHttpTransport::new(server.url()).unwrap();

        let params = serde_json::json!({
            "nested": {
                "array": [1, 2, 3],
                "string": "test"
            }
        });
        let result = transport.send_request("test", Some(params)).await;
        assert!(result.is_ok());
    }

    // ===== OAuth Tests =====

    #[tokio::test]
    async fn send_request_with_oauth_uses_bearer_token() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .match_header(
                "authorization",
                mockito::Matcher::Exact("Bearer oauth-access-token".to_string()),
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
            .create_async()
            .await;

        let oauth_profile = crate::profile::OAuthProfile {
            access_token: Some("oauth-access-token".to_string()),
            ..Default::default()
        };
        let profile =
            Profile::new("stale-api-key".to_string(), AuthType::OAuth).with_oauth(oauth_profile);
        let transport = McpHttpTransport::with_auth(server.url(), Some(profile)).unwrap();

        let result = transport.send_request("test", None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn send_request_with_oauth_missing_token_skips_auth() {
        let mut server = mockito::Server::new_async().await;

        let _mock = server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
            .create_async()
            .await;

        let oauth_profile = crate::profile::OAuthProfile {
            access_token: None,
            ..Default::default()
        };
        let profile =
            Profile::new("stale-api-key".to_string(), AuthType::OAuth).with_oauth(oauth_profile);
        let transport = McpHttpTransport::with_auth(server.url(), Some(profile)).unwrap();

        let result = transport.send_request("test", None).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn map_http_error_401_with_resource_metadata_emits_oauth_required() {
        let err = McpHttpTransport::map_http_error(
            reqwest::StatusCode::UNAUTHORIZED,
            "Access denied",
            Some("Bearer resource_metadata=\"https://example.com/metadata\""),
        );

        assert!(err.is_err());
        let err_msg = err.unwrap_err().to_string();
        assert!(err_msg.contains("OAuth required"));
        assert!(err_msg.contains("resource_metadata"));
    }

    #[tokio::test]
    async fn map_http_error_401_without_resource_metadata_falls_through() {
        let err = McpHttpTransport::map_http_error(
            reqwest::StatusCode::UNAUTHORIZED,
            "Invalid token",
            Some("Bearer realm=\"api\""),
        );

        assert!(err.is_err());
        let err_msg = err.unwrap_err().to_string();
        assert!(!err_msg.contains("OAuth required"));
        assert!(err_msg.contains("HTTP error"));
        assert!(err_msg.contains("401"));
    }

    #[tokio::test]
    async fn map_http_error_401_without_www_authenticate_falls_through() {
        let err = McpHttpTransport::map_http_error(
            reqwest::StatusCode::UNAUTHORIZED,
            "Invalid credentials",
            None,
        );

        assert!(err.is_err());
        let err_msg = err.unwrap_err().to_string();
        assert!(!err_msg.contains("OAuth required"));
        assert!(err_msg.contains("HTTP error"));
        assert!(err_msg.contains("401"));
    }
}
