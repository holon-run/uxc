//! Common protocol adapter types and trait shared across OpenAPI, GraphQL,
//! and JSON-RPC adapters.

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

/// Supported embedded schema protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolType {
    OpenAPI,
    JsonRpc,
    GraphQL,
}

impl ProtocolType {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProtocolType::OpenAPI => "openapi",
            ProtocolType::JsonRpc => "jsonrpc",
            ProtocolType::GraphQL => "graphql",
        }
    }
}

/// Operation summary returned by discovery.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Operation {
    pub operation_id: String,
    pub display_name: String,
    pub description: Option<String>,
    pub parameters: Vec<Parameter>,
    pub return_type: Option<String>,
}

/// Flattened parameter definition for CLI / tabular display.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Parameter {
    pub name: String,
    pub param_type: String,
    pub required: bool,
    pub description: Option<String>,
}

/// Rich operation metadata including JSON Schema for progressive discovery.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationDetail {
    pub operation_id: String,
    pub display_name: String,
    pub description: Option<String>,
    pub parameters: Vec<Parameter>,
    pub return_type: Option<String>,
    pub input_schema: Option<Value>,
}

/// Result of executing one adapter operation.
#[derive(Debug, Clone)]
pub struct ExecutionResult {
    pub data: Value,
    pub metadata: ExecutionMetadata,
}

/// Timing and HTTP transport metadata for an execution.
#[derive(Debug, Clone)]
pub struct ExecutionMetadata {
    pub duration_ms: u64,
    pub operation: String,
    pub response_status_code: Option<u16>,
    pub response_headers: HashMap<String, String>,
}

/// Low-level protocol adapter interface implemented by OpenAPI, GraphQL, and
/// JSON-RPC adapters.
#[async_trait]
pub trait ProtocolAdapter: Send + Sync {
    /// Get the protocol type this adapter handles.
    fn protocol_type(&self) -> ProtocolType;

    /// Detect if this adapter can handle the given endpoint.
    async fn can_handle(&self, url: &str) -> Result<bool>;

    /// Retrieve raw schema JSON from the endpoint.
    async fn fetch_schema(&self, url: &str) -> Result<Value>;

    /// List available operations.
    async fn list_operations(&self, url: &str) -> Result<Vec<Operation>>;

    /// Get rich metadata (including `input_schema`) for a specific operation.
    async fn describe_operation(&self, url: &str, operation: &str) -> Result<OperationDetail>;

    /// Execute an operation with named arguments.
    async fn execute(
        &self,
        url: &str,
        operation: &str,
        args: HashMap<String, Value>,
    ) -> Result<ExecutionResult>;
}
