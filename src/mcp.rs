//! Compatibility API for in-process MCP clients using UXC's named profiles.
//! For disk-free embedding, depend directly on `uxc-mcp`.

pub use uxc_mcp::{
    CollectEventsParams, CollectEventsResult, CollectedEvent, CredentialError, CredentialProvider,
    EventConsumptionDeclaration, EventConsumptionError, EventConsumptionMode, EventDescriptor,
    EventGapKind, EventInboxHints, EventInboxLifecycle, EventItem, EventRecoveryMode,
    EventStreamGap, EventStreamHandle, EventStreamMessage, EventWakeClass, ListEventsParams,
    ListEventsResult, ManagedCredentials, McpCallToolResult, McpCapabilities, McpDiscovery,
    McpError, McpRemoteErrorScope, McpRemoteFailure, McpServerInfo, McpSessionPolicy,
    McpSessionPool, McpSessionSnapshot, McpStructuredRemoteError, McpTimeouts, McpTool,
    PollEventsParams, PollEventsResult, ResolveEventParams, ResolveEventResult,
    ResolvedEventConsumption, ResolvedEventStream, RoutePredicate, RoutePredicateBranch,
    RoutePredicateMode, RoutePredicateOp, RoutePredicateTerm, StdioEnvMode, StreamEventsParams,
    VerifiedUpstreamIdentity, CLEAN_ENV_BASE_ALLOWLIST, CONSUMPTION_META_KEY,
};

use serde_json::Value;
use std::collections::HashMap;
use uxc_mcp as embedded;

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

/// Embedded HTTP authentication. There is no implicit host binding or login.
#[derive(Default)]
#[non_exhaustive]
pub enum McpHttpAuth {
    /// Do not read any UXC authentication configuration.
    #[default]
    Anonymous,
    /// Load and materialize the named UXC credential profile.
    Profile(String),
    /// Use credentials owned by the embedding application.
    ///
    /// This path never resolves or persists a profile through `~/.uxc/`.
    Managed(ManagedCredentials),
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

/// A negotiated MCP session with optional UXC profile support.
pub struct McpClient(embedded::McpClient);

impl McpClient {
    /// Connect and negotiate one stdio or Streamable HTTP session.
    pub async fn connect(options: McpConnectOptions) -> Result<Self, McpError> {
        let timeouts = options.timeouts;
        let stdio_env = options.stdio_env;
        if timeouts.connect.is_zero() || timeouts.request.is_zero() || timeouts.close.is_zero() {
            return Err(McpError::Configuration);
        }
        // Profile materialization shares the same total connect budget as negotiation.
        tokio::time::timeout(timeouts.connect, async {
            let endpoint = match options.endpoint {
                McpEndpoint::Stdio {
                    program,
                    args,
                    env_overrides,
                } => embedded::McpEndpoint::Stdio {
                    program,
                    args,
                    env_overrides,
                },
                McpEndpoint::StreamableHttp { url, auth } => {
                    let auth = match auth {
                        McpHttpAuth::Anonymous => embedded::McpHttpAuth::Anonymous,
                        McpHttpAuth::Managed(credentials) => {
                            embedded::McpHttpAuth::Managed(credentials)
                        }
                        McpHttpAuth::Profile(name) => {
                            embedded::McpEndpoint::validate_http_url(&url)?;
                            let profile = tokio::task::spawn_blocking(move || {
                                crate::auth::resolve_auth_for_endpoint("", Some(name))
                            })
                            .await
                            .map_err(|_| McpError::Authentication)?
                            .map_err(|_| McpError::Authentication)?
                            .ok_or(McpError::Authentication)?;
                            embedded::McpHttpAuth::Profile {
                                profile: Box::new(profile),
                                handle: crate::adapters::mcp::auth_handle::disk_auth_handle(),
                            }
                        }
                    };
                    embedded::McpEndpoint::StreamableHttp { url, auth }
                }
            };
            embedded::McpClient::connect(embedded::McpConnectOptions {
                endpoint,
                timeouts,
                stdio_env,
            })
            .await
            .map(Self)
        })
        .await
        .map_err(|_| McpError::Timeout)?
    }

    /// Return the discovery snapshot captured at connect time.
    pub async fn discover(&mut self) -> Result<McpDiscovery, McpError> {
        self.0.discover().await
    }

    /// Fetch the server's tools, across all catalog pages.
    pub async fn list_tools(&mut self) -> Result<Vec<McpTool>, McpError> {
        self.0.list_tools().await
    }

    /// Execute one tool call; tool-level errors are returned as data.
    pub async fn call_tool(
        &mut self,
        name: &str,
        arguments: Option<Value>,
    ) -> Result<McpCallToolResult, McpError> {
        self.0.call_tool(name, arguments).await
    }

    /// Fetch one page of event descriptors.
    pub async fn list_events_page(
        &mut self,
        params: ListEventsParams,
    ) -> Result<ListEventsResult, McpError> {
        self.0.list_events_page(params).await
    }

    /// Poll once for events. The returned cursor is `None` when the server
    /// sends `null` or omits it; string checkpoints are returned unchanged.
    pub async fn poll_events_once(
        &mut self,
        params: PollEventsParams,
    ) -> Result<PollEventsResult, McpError> {
        self.0.poll_events_once(params).await
    }

    /// Send one side-effect-free `events/resolve` request.
    pub async fn resolve_event(
        &mut self,
        params: ResolveEventParams,
    ) -> Result<ResolveEventResult, McpError> {
        self.0.resolve_event(params).await
    }

    /// Send one exclusive stream `events/collect` batch request.
    pub async fn collect_events_once(
        &mut self,
        params: CollectEventsParams,
    ) -> Result<CollectEventsResult, McpError> {
        self.0.collect_events_once(params).await
    }

    /// Open a push subscription.
    pub async fn open_event_stream(
        &mut self,
        params: StreamEventsParams,
    ) -> Result<EventStreamHandle, McpError> {
        self.0.open_event_stream(params).await
    }

    /// Wait for the next stream message, or return `None` after termination.
    pub async fn next_event_message(
        &mut self,
        handle: &mut EventStreamHandle,
    ) -> Option<EventStreamMessage> {
        self.0.next_event_message(handle).await
    }

    /// Cancel a push subscription.
    pub async fn close_event_stream(&mut self, handle: EventStreamHandle) -> Result<(), McpError> {
        self.0.close_event_stream(handle).await
    }

    /// Explicitly clean up the session.
    pub async fn close(self) -> Result<(), McpError> {
        self.0.close().await
    }
}
