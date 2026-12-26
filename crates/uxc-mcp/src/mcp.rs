//! Supported in-process MCP client API. No UXC CLI or daemon is required.
//!
//! Use one mutable session serially on a Tokio runtime. Dropping the client is
//! best effort; await [`McpClient::close`] for explicit cleanup.

mod events;
mod events_contract;
mod events_stream;

pub use events::{
    EventDescriptor, EventItem, ListEventsParams, ListEventsResult, PollEventsParams,
    PollEventsResult,
};
pub use events_contract::{
    CollectEventsParams, CollectEventsResult, CollectedEvent, EventConsumptionDeclaration,
    EventConsumptionError, EventConsumptionMode, EventGapKind, EventInboxHints,
    EventInboxLifecycle, EventRecoveryMode, EventStreamGap, EventWakeClass, ResolveEventParams,
    ResolveEventResult, ResolvedEventConsumption, ResolvedEventStream, RoutePredicate,
    RoutePredicateBranch, RoutePredicateMode, RoutePredicateOp, RoutePredicateTerm,
    VerifiedUpstreamIdentity, CONSUMPTION_META_KEY,
};
pub use events_stream::{
    EventStream, EventStreamEndReason, EventStreamMessage, StreamEventsParams,
    DEFAULT_EVENT_STREAM_BUFFER_CAPACITY,
};

use crate::auth_handle::HttpAuthHandle;
use crate::error::TransportFailure;
pub use crate::error::{
    McpRemoteErrorScope, McpRemoteFailure, McpStreamRejectionMessage, McpStructuredRemoteError,
};
use crate::http_transport::{managed_credentials_are_usable, McpHttpTransport};
use crate::profile::Profile;
use crate::stdio_client::McpStdioClient;
use crate::transport::StdioSpawnOptions;
pub use crate::transport::{StdioEnvMode, CLEAN_ENV_BASE_ALLOWLIST};
use crate::types::{CallToolResult, ServerCapabilities, ServerInfo, Tool};
pub use crate::{CredentialError, CredentialProvider, ManagedCredentials};
use serde_json::Value;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::time::timeout;

/// Endpoint configuration. Stdio executes a program directly, without a shell.
/// Deliberately not `Debug`: arguments, environment values and URLs may be secret.
#[non_exhaustive]
pub enum McpEndpoint {
    /// Local child process; environment overrides are layered onto either the
    /// inherited environment (default) or a minimal clean allowlist when
    /// [`McpConnectOptions::stdio_env`] is [`StdioEnvMode::Clean`].
    Stdio {
        /// Executable name or path.
        program: String,
        /// Individual arguments, not a shell command line.
        args: Vec<String>,
        /// Overrides applied only to the child.
        env_overrides: HashMap<String, String>,
    },
    /// Explicit Streamable HTTP endpoint. No legacy SSE transport or redirects.
    StreamableHttp {
        /// Complete `http` or `https` endpoint URL.
        url: String,
        /// Explicit authentication selection.
        auth: McpHttpAuth,
    },
}

impl McpEndpoint {
    /// Validate a Streamable HTTP URL without sending any requests.
    pub fn validate_http_url(url: &str) -> Result<(), McpError> {
        let parsed = url::Url::parse(url).map_err(|_| McpError::Configuration)?;
        if !matches!(parsed.scheme(), "http" | "https")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.fragment().is_some()
        {
            return Err(McpError::Configuration);
        }
        Ok(())
    }
}

/// Embedded HTTP authentication. There is no implicit host binding or login.
#[derive(Default)]
#[non_exhaustive]
pub enum McpHttpAuth {
    /// Do not read any UXC authentication configuration.
    #[default]
    Anonymous,
    /// Use credentials owned by the embedding application.
    ///
    /// If a provider is attached it supplies credentials before each send, and
    /// the provider owns renewal and persistence. No profile store is accessed.
    Managed(ManagedCredentials),
    /// Use a ready-to-send profile and host-provided refresh/persistence.
    Profile {
        /// Already resolved in-memory profile.
        profile: Box<Profile>,
        /// Host behavior invoked before a request to refresh the profile, if needed.
        handle: Arc<dyn HttpAuthHandle>,
    },
}

/// Independent, nonzero operation budgets.
#[derive(Debug, Clone, Copy)]
pub struct McpTimeouts {
    /// Endpoint setup and protocol negotiation.
    pub connect: Duration,
    /// One API request, including all pages or supporting RPCs.
    pub request: Duration,
    /// Explicit session cleanup.
    pub close: Duration,
}

impl Default for McpTimeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(30),
            request: Duration::from_secs(30),
            close: Duration::from_secs(5),
        }
    }
}

/// Connection options.
pub struct McpConnectOptions {
    /// Transport and its configuration.
    pub endpoint: McpEndpoint,
    /// Connect, request and close deadlines.
    pub timeouts: McpTimeouts,
    /// Environment inheritance mode for stdio subprocesses. Ignored for HTTP endpoints.
    /// Defaults to [`StdioEnvMode::Inherit`] for backward compatibility.
    pub stdio_env: StdioEnvMode,
}

impl McpConnectOptions {
    /// Configure an endpoint with the default timeouts and inherited stdio environment.
    pub fn new(endpoint: McpEndpoint) -> Self {
        Self {
            endpoint,
            timeouts: McpTimeouts::default(),
            stdio_env: StdioEnvMode::default(),
        }
    }

    /// Override connect, request, and close deadlines.
    pub fn with_timeouts(mut self, timeouts: McpTimeouts) -> Self {
        self.timeouts = timeouts;
        self
    }

    /// Configure the environment mode for stdio subprocesses.
    /// Ignored for Streamable HTTP endpoints.
    pub fn with_stdio_env(mut self, mode: StdioEnvMode) -> Self {
        self.stdio_env = mode;
        self
    }
}

/// Redacted client error. No raw adapter error, URL, or response is retained.
/// The only server text kept is the untrusted `error.message` of an
/// `events/stream` request rejected before the active confirmation, and it is
/// available only through [`McpError::stream_rejection_message`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum McpError {
    /// Invalid settings or a local program that could not be started.
    #[error("invalid MCP client configuration")]
    Configuration,
    /// Missing or unusable credentials, failed refresh or rejected authorization.
    #[error("MCP authentication failed")]
    Authentication,
    /// The configured operation budget was exceeded.
    #[error("MCP operation timed out")]
    Timeout,
    /// The connection or session is no longer usable.
    #[error("MCP session disconnected")]
    Disconnected,
    /// MCP handshake, response, or HTTP status failed.
    #[error("MCP protocol error (JSON-RPC code: {json_rpc_code:?})")]
    Protocol {
        /// Numeric JSON-RPC error code, if available.
        json_rpc_code: Option<i64>,
        /// Untrusted `error.message` when an `events/stream` request was
        /// rejected before the active confirmation; `None` otherwise. Read it
        /// with [`McpError::stream_rejection_message`].
        message: Option<McpStreamRejectionMessage>,
    },
    /// An embedded response carried a category or an observed HTTP status.
    #[error("{0}")]
    Remote(McpRemoteFailure),
    /// The poll result's cursor has the wrong JSON type.
    #[error("events/poll.cursor: expected string or null, got {actual}")]
    PollCursorType {
        /// JSON type name, without the offending value.
        actual: &'static str,
    },
    /// The collect result's cursor has the wrong JSON type.
    #[error("events/collect.cursor: expected string or null, got {actual}")]
    CollectCursorType {
        /// JSON type name, without the offending value.
        actual: &'static str,
    },
    /// The server did not negotiate a required capability.
    #[error("MCP capability is not supported")]
    UnsupportedCapability,
}

impl McpError {
    /// Numeric code from the JSON-RPC response envelope, if available.
    pub fn json_rpc_code(&self) -> Option<i64> {
        match self {
            Self::Protocol { json_rpc_code, .. } => *json_rpc_code,
            Self::Remote(failure) => failure.json_rpc_code,
            _ => None,
        }
    }

    /// Return a host-supplied category only if it matches the server's
    /// validated `error.data.code`. An unknown category returns `None`.
    ///
    /// Categories are diagnostic hints, not authenticated assertions. Pass
    /// only fixed identifiers (1–64 bytes of uppercase ASCII letters, digits
    /// or underscores, starting with a letter) known to the host.
    pub fn remote_category<'a>(&self, known: &[&'a str]) -> Option<&'a str> {
        let Self::Remote(failure) = self else {
            return None;
        };
        let category = failure.category.as_deref()?;
        known.iter().copied().find(|&known| known == category)
    }

    /// Return a validated contract v1 structured remote error classification,
    /// if the JSON-RPC `error.data` satisfied the closed v1 schema.
    pub fn structured_remote_error(&self) -> Option<&McpStructuredRemoteError> {
        match self {
            Self::Remote(failure) => failure.structured.as_ref(),
            _ => None,
        }
    }

    /// HTTP status observed by the MCP transport, never a status supplied in
    /// JSON-RPC `error.data` (which may describe a different service).
    pub fn http_status(&self) -> Option<u16> {
        match self {
            Self::Remote(failure) => failure.http_status,
            _ => None,
        }
    }

    /// Whether this was a local credential failure or HTTP 401/403.
    pub fn is_authentication(&self) -> bool {
        matches!(self, Self::Authentication) || matches!(self.http_status(), Some(401 | 403))
    }

    /// Whether the connection or session is no longer usable.
    pub fn is_disconnected(&self) -> bool {
        matches!(self, Self::Disconnected)
            || matches!(self, Self::Remote(failure) if failure.session_expired)
    }

    /// The untrusted `error.message` when the server rejected an
    /// `events/stream` request before the active confirmation. The string is
    /// empty when the server sent an empty message. `None` for every other
    /// failure, including rejections of regular requests.
    ///
    /// The text is server-controlled: sanitize it (strip control characters,
    /// redact credentials, bound the length) before display or storage.
    pub fn stream_rejection_message(&self) -> Option<&str> {
        match self {
            Self::Protocol { message, .. } => message.as_ref(),
            Self::Remote(failure) => failure.message.as_ref(),
            _ => None,
        }
        .map(McpStreamRejectionMessage::as_str)
    }

    pub(super) fn protocol() -> Self {
        Self::Protocol {
            json_rpc_code: None,
            message: None,
        }
    }

    fn from_transport(err: anyhow::Error) -> Self {
        let err = match err.downcast::<McpRemoteFailure>() {
            Ok(failure)
                if failure.category.is_some()
                    || failure.structured.is_some()
                    || failure.http_status.is_some() =>
            {
                return Self::Remote(failure);
            }
            Ok(failure) => {
                return Self::Protocol {
                    json_rpc_code: failure.json_rpc_code,
                    message: failure.message,
                };
            }
            Err(err) => err,
        };
        if err.is::<tokio::time::error::Elapsed>() {
            return Self::Timeout;
        }
        if let Some(failure) = err.downcast_ref::<TransportFailure>() {
            return match failure {
                TransportFailure::Authentication => Self::Authentication,
                TransportFailure::StdioTimeout(..) => Self::Timeout,
                TransportFailure::StdioDisconnected(_) | TransportFailure::SessionExpired => {
                    Self::Disconnected
                }
                TransportFailure::HttpStatus(status) => {
                    Self::Remote(McpRemoteFailure::http(*status, false))
                }
                TransportFailure::Rpc(code) => Self::Protocol {
                    json_rpc_code: Some(*code),
                    message: None,
                },
            };
        }
        if let Some(err) = err.downcast_ref::<reqwest::Error>() {
            return if err.is_timeout() {
                Self::Timeout
            } else if err.is_builder() {
                Self::Configuration
            } else {
                Self::Disconnected
            };
        }
        Self::protocol()
    }
}

/// Server identity reported during negotiation.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct McpServerInfo {
    /// Server implementation name.
    pub name: String,
    /// Server implementation version.
    pub version: String,
}

/// Explicitly modeled server capabilities. These are advertisements, not grants.
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct McpCapabilities {
    /// The server advertises tools.
    pub tools: bool,
    /// The server advertises resources.
    pub resources: bool,
    /// The server advertises prompts.
    pub prompts: bool,
    /// The server advertises the MCP Events extension.
    pub events: bool,
}

impl McpCapabilities {
    fn from_adapter(value: &ServerCapabilities) -> Self {
        Self {
            tools: value.tools.is_some(),
            resources: value.resources.is_some(),
            prompts: value.prompts.is_some(),
            events: value.supports_events(),
        }
    }
}

/// Discovery snapshot captured during connection.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct McpDiscovery {
    /// Identity, if supplied by the server.
    pub server_info: Option<McpServerInfo>,
    /// Negotiated MCP protocol version.
    pub protocol_version: String,
    /// Server capabilities advertised at handshake.
    pub capabilities: McpCapabilities,
    /// Optional server instructions. Treat them as untrusted content.
    pub instructions: Option<String>,
}

impl McpDiscovery {
    fn new(
        version: &str,
        server: Option<&ServerInfo>,
        capabilities: McpCapabilities,
        instructions: Option<&str>,
    ) -> Self {
        Self {
            server_info: server.map(|server| McpServerInfo {
                name: server.name.clone(),
                version: server.version.clone(),
            }),
            protocol_version: version.to_owned(),
            capabilities,
            instructions: instructions.map(str::to_owned),
        }
    }
}

/// A discovered tool.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct McpTool {
    /// Stable tool name within this server's catalog.
    pub name: String,
    /// Optional display title.
    pub title: Option<String>,
    /// Optional untrusted server description.
    pub description: Option<String>,
    /// Dynamic input JSON Schema.
    pub input_schema: Option<Value>,
    /// Dynamic output JSON Schema, if provided.
    pub output_schema: Option<Value>,
}

impl McpTool {
    fn from_adapter(tool: Tool) -> Self {
        Self {
            name: tool.name,
            title: tool.title,
            description: tool.description,
            input_schema: tool.inputSchema,
            output_schema: tool.outputSchema,
        }
    }
}

/// Redacted result of one `tools/call` execution. All server-supplied fields
/// are untrusted data.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct McpCallToolResult {
    /// Whether the server reports the execution as a tool-level error.
    pub is_error: bool,
    /// Untrusted content blocks, in server order.
    pub content: Vec<Value>,
    /// Untrusted structured output, if provided.
    pub structured_content: Option<Value>,
    /// Opaque continuation state, if provided.
    pub request_state: Option<String>,
    /// Server extension metadata (`_meta`), if provided.
    pub meta: Option<Value>,
}

impl McpCallToolResult {
    fn from_adapter(result: CallToolResult) -> Self {
        Self {
            is_error: result.isError.unwrap_or(false),
            content: result.content.into_iter().map(|c| c.0).collect(),
            structured_content: result.structuredContent,
            request_state: result.requestState,
            meta: result.meta,
        }
    }
}

enum Session {
    Stdio(Box<McpStdioClient>),
    Http(Box<McpHttpTransport>),
}

/// A negotiated MCP session. With a managed credential provider, an HTTP
/// 401 can trigger one replay with replacement credentials.
///
/// Reconnect explicitly after timeout, disconnect, or cancellation of a request
/// future; its server-side outcome may be unknown. Close the old client first
/// if possible. Discovery is a snapshot, not a liveness check.
pub struct McpClient {
    session: Session,
    discovery: McpDiscovery,
    timeouts: McpTimeouts,
    usable: bool,
}

impl McpClient {
    /// Connect and negotiate one stdio or Streamable HTTP session.
    pub async fn connect(options: McpConnectOptions) -> Result<Self, McpError> {
        let timeouts = options.timeouts;
        if timeouts.connect.is_zero() || timeouts.request.is_zero() || timeouts.close.is_zero() {
            return Err(McpError::Configuration);
        }
        timeout(timeouts.connect, Self::connect_inner(options))
            .await
            .map_err(|_| McpError::Timeout)?
    }

    async fn connect_inner(options: McpConnectOptions) -> Result<Self, McpError> {
        let timeouts = options.timeouts;
        let stdio_env = options.stdio_env;
        let (session, discovery) = match options.endpoint {
            McpEndpoint::Stdio {
                program,
                args,
                env_overrides,
            } => {
                if program.is_empty() {
                    return Err(McpError::Configuration);
                }
                let transport = McpStdioClient::connect_embedded(
                    &program,
                    &args,
                    StdioSpawnOptions {
                        env_overrides: env_overrides.into_iter().collect(),
                        cwd: None,
                        env_mode: stdio_env,
                    },
                    timeouts.connect,
                )
                .await
                .map_err(|err| {
                    if err.downcast_ref::<std::io::Error>().is_some() {
                        McpError::Configuration
                    } else {
                        McpError::from_transport(err)
                    }
                })?;
                let discovery = McpDiscovery::new(
                    transport.protocol_version(),
                    transport.server_info(),
                    transport
                        .server_capabilities()
                        .map(McpCapabilities::from_adapter)
                        .unwrap_or_default(),
                    transport.instructions(),
                );
                (Session::Stdio(Box::new(transport)), discovery)
            }
            McpEndpoint::StreamableHttp { url, auth } => {
                McpEndpoint::validate_http_url(&url)?;
                let budget = timeouts.connect.max(timeouts.request).max(timeouts.close);
                let mut transport = match auth {
                    McpHttpAuth::Anonymous => McpHttpTransport::embedded(url, None, budget),
                    McpHttpAuth::Profile { profile, handle } => {
                        McpHttpTransport::embedded_with_handle(url, Some(*profile), budget, handle)
                    }
                    McpHttpAuth::Managed(credentials) => {
                        if credentials.provider().is_none()
                            && !managed_credentials_are_usable(&credentials)
                        {
                            return Err(McpError::Configuration);
                        }
                        McpHttpTransport::embedded(url, None, budget).map(|mut transport| {
                            transport.set_managed_credentials(credentials);
                            transport
                        })
                    }
                }
                .map_err(|_| McpError::Configuration)?;
                let result = transport
                    .initialize_embedded()
                    .await
                    .map_err(McpError::from_transport)?;
                let discovery = McpDiscovery::new(
                    &result.protocolVersion,
                    result.serverInfo.as_ref(),
                    McpCapabilities::from_adapter(&result.capabilities),
                    result.instructions.as_deref(),
                );
                (Session::Http(Box::new(transport)), discovery)
            }
        };
        Ok(Self {
            session,
            discovery,
            timeouts,
            usable: true,
        })
    }

    /// Build a client over an already-connected stdio session. Tests use
    /// this to drive the session from an in-process fake server.
    #[cfg(test)]
    pub(crate) fn from_stdio_for_test(transport: McpStdioClient, timeouts: McpTimeouts) -> Self {
        let discovery = McpDiscovery::new(
            transport.protocol_version(),
            transport.server_info(),
            transport
                .server_capabilities()
                .map(McpCapabilities::from_adapter)
                .unwrap_or_default(),
            transport.instructions(),
        );
        Self {
            session: Session::Stdio(Box::new(transport)),
            discovery,
            timeouts,
            usable: true,
        }
    }

    /// Return the discovery snapshot without performing any RPC.
    pub async fn discover(&mut self) -> Result<McpDiscovery, McpError> {
        Ok(self.discovery.clone())
    }

    /// Return whether this client is still usable without performing an RPC.
    ///
    /// For stdio sessions this also checks whether the child process has exited.
    pub fn is_usable(&mut self) -> bool {
        if !self.usable {
            return false;
        }
        if let Session::Stdio(transport) = &mut self.session {
            if transport.child_has_exited().unwrap_or(true) {
                self.usable = false;
                return false;
            }
        }
        true
    }

    /// Return `"stdio"` or `"streamable_http"`.
    pub fn transport_kind(&self) -> &'static str {
        match &self.session {
            Session::Stdio(_) => "stdio",
            Session::Http(_) => "streamable_http",
        }
    }

    /// Return the OS child PID when backed by a stdio subprocess.
    pub fn child_id(&self) -> Option<u32> {
        match &self.session {
            Session::Stdio(transport) => transport.child_id(),
            Session::Http(_) => None,
        }
    }

    /// Drain pending server notifications and report whether
    /// `notifications/tools/list_changed` was observed.
    pub async fn drain_tools_list_changed(&mut self) -> bool {
        match &mut self.session {
            Session::Stdio(transport) => transport
                .drain_notifications()
                .await
                .into_iter()
                .any(|n| n.method == "notifications/tools/list_changed"),
            Session::Http(_) => false,
        }
    }

    /// List tools, transparently following catalog pages within one request budget.
    /// Returns an empty catalog if the server does not advertise tools.
    pub async fn list_tools(&mut self) -> Result<Vec<McpTool>, McpError> {
        let budget = self.start_request()?;
        if !self.discovery.capabilities.tools {
            self.usable = true;
            return Ok(Vec::new());
        }
        let result = timeout(budget, async {
            match &mut self.session {
                Session::Stdio(transport) => transport.list_tools_with_timeout(budget).await,
                Session::Http(transport) => transport.list_tools().await,
            }
        })
        .await;
        self.finish_request(result)
            .map(|tools| tools.into_iter().map(McpTool::from_adapter).collect())
    }

    /// Execute one tool call within a single request budget. A tool-level
    /// error is returned as data (`is_error`), not as `Err`.
    pub async fn call_tool(
        &mut self,
        name: &str,
        arguments: Option<Value>,
    ) -> Result<McpCallToolResult, McpError> {
        let budget = self.start_request()?;
        if name.is_empty() {
            self.usable = true;
            return Err(McpError::Configuration);
        }
        if !self.discovery.capabilities.tools {
            self.usable = true;
            return Err(McpError::UnsupportedCapability);
        }
        let result = timeout(budget, async {
            match &mut self.session {
                Session::Stdio(transport) => {
                    transport
                        .call_tool_with_timeout(name, arguments, budget)
                        .await
                }
                Session::Http(transport) => transport.call_tool(name, arguments).await,
            }
        })
        .await;
        self.finish_request(result)
            .map(McpCallToolResult::from_adapter)
    }

    /// Consume the session. Stdio closes stdin, then kills and reaps the direct
    /// child if necessary. Stateful HTTP attempts a single DELETE; 404 and 405
    /// are accepted. Local resources are released even if close fails.
    pub async fn close(mut self) -> Result<(), McpError> {
        let budget = self.timeouts.close;
        timeout(budget, async {
            match &mut self.session {
                Session::Stdio(transport) => transport.kill_and_wait(budget / 2).await,
                Session::Http(transport) => transport.close_embedded().await,
            }
        })
        .await
        .map_err(|_| McpError::Timeout)?
        .map_err(McpError::from_transport)
    }

    fn start_request(&mut self) -> Result<Duration, McpError> {
        if !self.usable {
            return Err(McpError::Disconnected);
        }
        // If the caller drops the future, do not reuse the session implicitly.
        self.usable = false;
        Ok(self.timeouts.request)
    }

    fn finish_request<T>(
        &mut self,
        value: Result<anyhow::Result<T>, tokio::time::error::Elapsed>,
    ) -> Result<T, McpError> {
        let result = value
            .map_err(|_| McpError::Timeout)
            .and_then(|result| result.map_err(McpError::from_transport));
        self.usable = !result
            .as_ref()
            .is_err_and(|err| matches!(err, McpError::Timeout) || err.is_disconnected());
        result
    }
}
