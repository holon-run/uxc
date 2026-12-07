//! Embedder-friendly, feature-gated client library for OpenAPI, GraphQL, and
//! JSON-RPC schema APIs (excluding gRPC, CLI, daemon, SQLite, and `~/.uxc/`).
//!
//! Shares [`ManagedCredentials`] and [`CredentialProvider`] with [`uxc_mcp`] so
//! host runtimes (such as Holon) can reuse a single credential provider across
//! MCP and schema-based HTTP APIs.

pub mod adapter;
pub mod auth;
pub mod cache;
pub mod error;
pub mod schema_mapping;

#[cfg(any(feature = "openapi", feature = "graphql", feature = "jsonrpc"))]
mod http;

#[cfg(feature = "graphql")]
pub mod graphql;
#[cfg(feature = "jsonrpc")]
pub mod jsonrpc;
#[cfg(feature = "openapi")]
pub mod openapi;

#[cfg(any(feature = "openapi", feature = "graphql", feature = "jsonrpc"))]
pub mod client;

#[cfg(feature = "mcp")]
pub use uxc_mcp;

pub use adapter::{
    ExecutionMetadata, ExecutionResult, Operation, OperationDetail, Parameter, ProtocolAdapter,
    ProtocolType,
};
pub use auth::ClientAuth;
pub use cache::{InMemorySchemaCache, SchemaCache, SchemaCacheResult};
pub use error::{redact_secrets, AdapterError, ClientError};
pub use schema_mapping::{
    BuiltinSchemaMappingResolver, MappingSource, NoopSchemaMappingResolver, ResolvedSchemaMapping,
    SchemaMappingResolver,
};
pub use uxc_mcp::auth_handle::{default_auth_handle, HttpAuthHandle, NoopHttpAuthHandle};
pub use uxc_mcp::{CredentialError, CredentialProvider, ManagedCredentials};

#[cfg(any(feature = "openapi", feature = "graphql", feature = "jsonrpc"))]
pub use client::{
    ClientProtocol, InvokeOutcome, OperationSpec, ServiceInfo, UxcClient, UxcClientOptions,
    DEFAULT_CLIENT_TIMEOUT,
};
