//! Unified high-level embedder client across OpenAPI, GraphQL, and JSON-RPC.
//!
//! Designed for host runtimes (such as Holon) that manage credentials and
//! authorization policies themselves and need a clean, zero-`~/.uxc/` surface
//! for `discover`, `list_operations`, `describe_operation`, and `invoke`.

use crate::adapter::{ProtocolAdapter, ProtocolType};
use crate::auth::ClientAuth;
use crate::cache::InMemorySchemaCache;
use crate::error::{redact_secrets, AdapterError, ClientError};
use crate::http::{matches_origin, HttpTransport, OutboundRejection};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use url::Url;
use uxc_mcp::CredentialError;

#[cfg(feature = "graphql")]
use crate::graphql::GraphQLAdapter;
#[cfg(feature = "jsonrpc")]
use crate::jsonrpc::JsonRpcAdapter;
#[cfg(feature = "openapi")]
use crate::openapi::OpenAPIAdapter;

/// Default per-request HTTP timeout when none is specified.
pub const DEFAULT_CLIENT_TIMEOUT: Duration = Duration::from_secs(30);

/// Protocol kind supported by [`UxcClient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientProtocol {
    #[cfg(feature = "openapi")]
    OpenApi,
    #[cfg(feature = "graphql")]
    GraphQl,
    #[cfg(feature = "jsonrpc")]
    JsonRpc,
}

impl ClientProtocol {
    pub fn as_str(&self) -> &'static str {
        match *self {
            #[cfg(feature = "openapi")]
            Self::OpenApi => "openapi",
            #[cfg(feature = "graphql")]
            Self::GraphQl => "graphql",
            #[cfg(feature = "jsonrpc")]
            Self::JsonRpc => "jsonrpc",
        }
    }
}

/// Configuration for constructing a [`UxcClient`].
#[derive(Debug, Clone)]
pub struct UxcClientOptions {
    /// Target protocol adapter to use.
    pub protocol: ClientProtocol,
    /// Runtime endpoint URL (`http://` or `https://`).
    pub endpoint_url: String,
    /// Optional explicit schema URL or local schema file path (OpenAPI / OpenRPC).
    pub schema_url: Option<String>,
    /// Host-managed authentication material or anonymous access.
    pub auth: ClientAuth,
    /// Per-request timeout.
    pub timeout: Duration,
    /// Optional extra non-secret static request headers (OpenAPI).
    pub request_headers: HashMap<String, String>,
}

impl UxcClientOptions {
    pub fn new(protocol: ClientProtocol, endpoint_url: impl Into<String>) -> Self {
        Self {
            protocol,
            endpoint_url: endpoint_url.into(),
            schema_url: None,
            auth: ClientAuth::Anonymous,
            timeout: DEFAULT_CLIENT_TIMEOUT,
            request_headers: HashMap::new(),
        }
    }

    pub fn with_schema_url(mut self, schema_url: impl Into<String>) -> Self {
        self.schema_url = Some(schema_url.into());
        self
    }

    pub fn with_auth(mut self, auth: ClientAuth) -> Self {
        self.auth = auth;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_request_headers(mut self, headers: HashMap<String, String>) -> Self {
        self.request_headers = headers;
        self
    }
}

/// Service metadata returned by [`UxcClient::discover`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceInfo {
    pub protocol: ClientProtocol,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Normalized operation definition returned by [`UxcClient::list_operations`]
/// and [`UxcClient::describe_operation`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OperationSpec {
    pub operation_id: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
}

/// Result returned by [`UxcClient::invoke`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvokeOutcome {
    pub operation_id: String,
    pub data: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    pub duration_ms: u64,
}

enum InnerAdapter {
    #[cfg(feature = "openapi")]
    OpenApi(OpenAPIAdapter),
    #[cfg(feature = "graphql")]
    GraphQl(GraphQLAdapter),
    #[cfg(feature = "jsonrpc")]
    JsonRpc(JsonRpcAdapter),
}

impl InnerAdapter {
    fn as_adapter(&self) -> &dyn ProtocolAdapter {
        match self {
            #[cfg(feature = "openapi")]
            Self::OpenApi(a) => a,
            #[cfg(feature = "graphql")]
            Self::GraphQl(a) => a,
            #[cfg(feature = "jsonrpc")]
            Self::JsonRpc(a) => a,
        }
    }

    fn observed_secrets(&self) -> Vec<String> {
        match self {
            #[cfg(feature = "openapi")]
            Self::OpenApi(a) => a.observed_secrets(),
            #[cfg(feature = "graphql")]
            Self::GraphQl(a) => a.observed_secrets(),
            #[cfg(feature = "jsonrpc")]
            Self::JsonRpc(a) => a.observed_secrets(),
        }
    }
}

/// Unified embedder client for OpenAPI, GraphQL, and JSON-RPC endpoints.
///
/// Uses an internal in-memory schema cache so schema discovery, operation
/// listing, and invocation do not repeatedly re-fetch the remote schema, and
/// never reads or writes `~/.uxc/`.
pub struct UxcClient {
    protocol: ClientProtocol,
    endpoint_url: String,
    schema_cache: Arc<InMemorySchemaCache>,
    inner: InnerAdapter,
}

impl UxcClient {
    /// Construct a new client after validating `options`.
    pub fn new(options: UxcClientOptions) -> Result<Self, ClientError> {
        Self::new_inner(options, None)
    }

    /// Constrain HTTP requests to a single origin approved by the host.
    ///
    /// `approved_origin` must be an HTTP(S) origin (scheme, host, and optional
    /// port), without credentials, path other than `/`, query, or fragment.
    /// The endpoint and final URLs for remote schema requests, invocations and
    /// auth retries must match it. Local schema files still work. This mode
    /// does not follow redirects (even same-origin ones) or use system proxies.
    /// This is a URL-origin check, not an IP or network egress allowlist.
    pub fn new_with_allowed_origin(
        options: UxcClientOptions,
        approved_origin: &str,
    ) -> Result<Self, ClientError> {
        let origin = Url::parse(approved_origin)
            .ok()
            .filter(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.path() == "/"
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
            .ok_or_else(|| {
                ClientError::Configuration("approved origin must be an HTTP(S) origin".to_string())
            })?;
        Self::new_inner(options, Some(origin.origin()))
    }

    fn new_inner(
        options: UxcClientOptions,
        allowed_origin: Option<url::Origin>,
    ) -> Result<Self, ClientError> {
        let endpoint = options.endpoint_url.trim();
        let parsed = Url::parse(endpoint)
            .map_err(|_| ClientError::Configuration("invalid endpoint URL".to_string()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(ClientError::Configuration(
                "endpoint URL must use http or https".to_string(),
            ));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(ClientError::Configuration(
                "endpoint URL must not contain embedded credentials".to_string(),
            ));
        }

        let transport = allowed_origin
            .map(|origin| {
                if !matches_origin(&parsed, &origin) {
                    return Err(ClientError::Configuration(
                        "endpoint URL is outside the approved HTTP origin".to_string(),
                    ));
                }
                HttpTransport::origin_bound(origin).map_err(|_| {
                    ClientError::Configuration(
                        "failed to create origin-bound HTTP client".to_string(),
                    )
                })
            })
            .transpose()?;

        let schema_cache = Arc::new(InMemorySchemaCache::new());
        let cache_dyn: Arc<dyn crate::cache::SchemaCache> = schema_cache.clone();

        let inner = match options.protocol {
            #[cfg(feature = "openapi")]
            ClientProtocol::OpenApi => {
                let mut adapter = transport
                    .map_or_else(OpenAPIAdapter::new, OpenAPIAdapter::with_transport)
                    .with_cache(cache_dyn)
                    .with_timeout(Some(options.timeout))
                    .with_schema_url_override(options.schema_url)
                    .with_request_headers(options.request_headers);
                if let ClientAuth::Managed(creds) = options.auth {
                    adapter = adapter.with_managed_credentials(creds);
                }
                InnerAdapter::OpenApi(adapter)
            }
            #[cfg(feature = "graphql")]
            ClientProtocol::GraphQl => {
                let mut adapter = transport
                    .map_or_else(GraphQLAdapter::new, GraphQLAdapter::with_transport)
                    .with_cache(cache_dyn)
                    .with_timeout(Some(options.timeout));
                if let ClientAuth::Managed(creds) = options.auth {
                    adapter = adapter.with_managed_credentials(creds);
                }
                InnerAdapter::GraphQl(adapter)
            }
            #[cfg(feature = "jsonrpc")]
            ClientProtocol::JsonRpc => {
                let mut adapter = transport
                    .map_or_else(JsonRpcAdapter::new, JsonRpcAdapter::with_transport)
                    .with_cache(cache_dyn)
                    .with_timeout(Some(options.timeout))
                    .with_schema_url_override(options.schema_url);
                if let ClientAuth::Managed(creds) = options.auth {
                    adapter = adapter.with_managed_credentials(creds);
                }
                InnerAdapter::JsonRpc(adapter)
            }
        };

        Ok(Self {
            protocol: options.protocol,
            endpoint_url: endpoint.to_string(),
            schema_cache,
            inner,
        })
    }

    /// Return the configured protocol.
    pub fn protocol(&self) -> ClientProtocol {
        self.protocol
    }

    /// Clear the in-memory schema cache so the next call re-fetches from upstream.
    pub fn clear_schema_cache(&self) {
        self.schema_cache.clear();
    }

    /// Fetch upstream schema metadata and summarize service identity.
    pub async fn discover(&self) -> Result<ServiceInfo, ClientError> {
        let schema = self
            .inner
            .as_adapter()
            .fetch_schema(&self.endpoint_url)
            .await
            .map_err(|err| self.classify_error(err))?;

        let (title, version, description) = match self.inner.as_adapter().protocol_type() {
            ProtocolType::OpenAPI | ProtocolType::JsonRpc => {
                let info = schema.get("info").and_then(Value::as_object);
                (
                    info.and_then(|i| i.get("title"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    info.and_then(|i| i.get("version"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    info.and_then(|i| i.get("description"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                )
            }
            ProtocolType::GraphQL => {
                let query_desc = schema
                    .pointer("/data/__schema/queryType/description")
                    .or_else(|| schema.pointer("/__schema/queryType/description"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                (Some("GraphQL".to_string()), None, query_desc)
            }
        };

        Ok(ServiceInfo {
            protocol: self.protocol,
            title,
            version,
            description,
        })
    }

    /// Discover all operations sorted deterministically by `operation_id`,
    /// including each operation's JSON `input_schema`.
    pub async fn list_operations(&self) -> Result<Vec<OperationSpec>, ClientError> {
        let adapter = self.inner.as_adapter();
        let mut ops = adapter
            .list_operations(&self.endpoint_url)
            .await
            .map_err(|err| self.classify_error(err))?;
        ops.sort_by(|a, b| a.operation_id.cmp(&b.operation_id));

        let mut specs = Vec::with_capacity(ops.len());
        for op in ops {
            let detail = adapter
                .describe_operation(&self.endpoint_url, &op.operation_id)
                .await
                .map_err(|err| self.classify_error(err))?;
            specs.push(OperationSpec {
                operation_id: detail.operation_id,
                display_name: detail.display_name,
                description: detail.description,
                input_schema: detail.input_schema,
                output_schema: None,
            });
        }
        Ok(specs)
    }

    /// Retrieve detailed metadata and JSON `input_schema` for one operation.
    pub async fn describe_operation(
        &self,
        operation_id: &str,
    ) -> Result<OperationSpec, ClientError> {
        let detail = self
            .inner
            .as_adapter()
            .describe_operation(&self.endpoint_url, operation_id)
            .await
            .map_err(|err| self.classify_error(err))?;

        Ok(OperationSpec {
            operation_id: detail.operation_id,
            display_name: detail.display_name,
            description: detail.description,
            input_schema: detail.input_schema,
            output_schema: None,
        })
    }

    /// Invoke one operation with a JSON object (or `Value::Null` for empty args).
    pub async fn invoke(
        &self,
        operation_id: &str,
        arguments: Value,
    ) -> Result<InvokeOutcome, ClientError> {
        let args_map: HashMap<String, Value> = match arguments {
            Value::Null => HashMap::new(),
            Value::Object(map) => map.into_iter().collect(),
            _ => {
                return Err(ClientError::InvalidArguments(
                    "arguments must be a JSON object or null".to_string(),
                ));
            }
        };

        let result = self
            .inner
            .as_adapter()
            .execute(&self.endpoint_url, operation_id, args_map)
            .await
            .map_err(|err| self.classify_error(err))?;

        Ok(InvokeOutcome {
            operation_id: result.metadata.operation,
            data: result.data,
            status_code: result.metadata.response_status_code,
            duration_ms: result.metadata.duration_ms,
        })
    }

    /// Convenience helper accepting an explicit JSON object map.
    pub async fn invoke_object(
        &self,
        operation_id: &str,
        arguments: Map<String, Value>,
    ) -> Result<InvokeOutcome, ClientError> {
        self.invoke(operation_id, Value::Object(arguments)).await
    }

    fn classify_error(&self, err: anyhow::Error) -> ClientError {
        if let Some(rejection) = OutboundRejection::find(&err) {
            return ClientError::Upstream {
                status: rejection.status(),
                message: rejection.to_string(),
            };
        }
        let secrets = self.inner.observed_secrets();

        if err.chain().any(|cause| {
            cause.is::<CredentialError>() || cause.is::<uxc_mcp::error::McpAuthError>()
        }) {
            return ClientError::Authentication;
        }

        if let Some(adapter_err) = err
            .chain()
            .find_map(|cause| cause.downcast_ref::<AdapterError>())
        {
            return match adapter_err {
                AdapterError::OperationNotFound(op) => {
                    ClientError::OperationNotFound(redact_secrets(op, &secrets))
                }
                AdapterError::InvalidArguments(msg) => {
                    ClientError::InvalidArguments(redact_secrets(msg, &secrets))
                }
                AdapterError::HttpError {
                    status_code,
                    message,
                } => match *status_code {
                    401 | 403 => ClientError::Authentication,
                    429 => ClientError::RateLimited,
                    408 | 504 => ClientError::Timeout,
                    status => ClientError::Upstream {
                        status: Some(status),
                        message: redact_secrets(message, &secrets),
                    },
                },
                AdapterError::SchemaRetrievalFailed(msg) => ClientError::Upstream {
                    status: None,
                    message: redact_secrets(msg, &secrets),
                },
            };
        }

        if let Some(req_err) = err
            .chain()
            .find_map(|cause| cause.downcast_ref::<reqwest::Error>())
        {
            if req_err.is_timeout() {
                return ClientError::Timeout;
            }
            if let Some(status) = req_err.status() {
                return match status.as_u16() {
                    401 | 403 => ClientError::Authentication,
                    429 => ClientError::RateLimited,
                    408 | 504 => ClientError::Timeout,
                    code => ClientError::Upstream {
                        status: Some(code),
                        message: redact_secrets(&format!("{err:#}"), &secrets),
                    },
                };
            }
        }

        let formatted = format!("{err:#}");
        let lower = formatted.to_ascii_lowercase();
        if lower.contains("401 unauthorized")
            || lower.contains("http 401")
            || lower.contains("http 403")
        {
            return ClientError::Authentication;
        }
        if lower.contains("429 too many requests") || lower.contains("http 429") {
            return ClientError::RateLimited;
        }
        if lower.contains("timed out") {
            return ClientError::Timeout;
        }

        ClientError::Upstream {
            status: None,
            message: redact_secrets(&formatted, &secrets),
        }
    }
}
