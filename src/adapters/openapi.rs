//! CLI wrapper around [`uxc_client::openapi::OpenAPIAdapter`] injecting UXC's
//! disk-backed OAuth handle, schema cache, and user schema mappings.

use super::{
    map_client_adapter_error, Adapter, CliSchemaCacheBridge, ExecutionResult, Operation,
    OperationDetail, ProtocolType,
};
use crate::adapters::mcp::auth_handle::disk_auth_handle;
use crate::auth::Profile;
use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use uxc_client::ProtocolAdapter;

#[derive(Debug, Default)]
struct CliSchemaMappingResolver;

impl uxc_client::SchemaMappingResolver for CliSchemaMappingResolver {
    fn resolve_openapi(&self, target_url: &str) -> Option<uxc_client::ResolvedSchemaMapping> {
        let resolved = crate::schema_mapping::resolve_openapi_schema_mapping(target_url)?;
        let source = match resolved.source {
            crate::schema_mapping::MappingSource::Builtin => uxc_client::MappingSource::Builtin,
            crate::schema_mapping::MappingSource::UserConfig => {
                uxc_client::MappingSource::UserConfig
            }
        };
        Some(uxc_client::ResolvedSchemaMapping {
            schema_url: resolved.schema_url,
            source,
        })
    }
}

pub struct OpenAPIAdapter {
    inner: uxc_client::openapi::OpenAPIAdapter,
}

impl OpenAPIAdapter {
    pub(crate) const SCHEMA_ENDPOINTS: [&'static str; 7] =
        uxc_client::openapi::OpenAPIAdapter::SCHEMA_ENDPOINTS;

    pub fn new() -> Self {
        Self {
            inner: uxc_client::openapi::OpenAPIAdapter::new()
                .with_auth_handle(disk_auth_handle())
                .with_schema_mapping(Arc::new(CliSchemaMappingResolver)),
        }
    }

    pub fn with_cache(mut self, cache: Arc<dyn crate::cache::Cache>) -> Self {
        self.inner = self.inner.with_cache(Arc::new(CliSchemaCacheBridge(cache)));
        self
    }

    pub fn with_auth(mut self, profile: Profile) -> Self {
        self.inner = self.inner.with_auth(profile);
        self
    }

    pub fn with_schema_url_override(mut self, schema_url: Option<String>) -> Self {
        self.inner = self.inner.with_schema_url_override(schema_url);
        self
    }

    pub fn with_refresh_schema(mut self, refresh: bool) -> Self {
        self.inner = self.inner.with_refresh_schema(refresh);
        self
    }

    pub fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.inner = self.inner.with_timeout(timeout);
        self
    }

    pub fn with_request_headers(mut self, headers: HashMap<String, String>) -> Self {
        self.inner = self.inner.with_request_headers(headers);
        self
    }
}

impl Default for OpenAPIAdapter {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Adapter for OpenAPIAdapter {
    fn protocol_type(&self) -> ProtocolType {
        ProtocolType::OpenAPI
    }

    async fn can_handle(&self, url: &str) -> Result<bool> {
        self.inner
            .can_handle(url)
            .await
            .map_err(map_client_adapter_error)
    }

    async fn fetch_schema(&self, url: &str) -> Result<Value> {
        self.inner
            .fetch_schema(url)
            .await
            .map_err(map_client_adapter_error)
    }

    async fn list_operations(&self, url: &str) -> Result<Vec<Operation>> {
        self.inner
            .list_operations(url)
            .await
            .map_err(map_client_adapter_error)
    }

    async fn describe_operation(&self, url: &str, operation: &str) -> Result<OperationDetail> {
        self.inner
            .describe_operation(url, operation)
            .await
            .map_err(map_client_adapter_error)
    }

    async fn execute(
        &self,
        url: &str,
        operation: &str,
        args: HashMap<String, Value>,
    ) -> Result<ExecutionResult> {
        self.inner
            .execute(url, operation, args)
            .await
            .map_err(map_client_adapter_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn execute_with_oauth_401_refreshes_and_retries() {
        let mut server = mockito::Server::new_async().await;
        let schema_url = format!("{}/openapi.json", server.url());
        let token_endpoint = format!("{}/token", server.url());

        let _schema = server
            .mock("GET", "/openapi.json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                  "openapi": "3.0.0",
                  "info": {"title":"Test","version":"1.0.0"},
                  "paths": {
                    "/health": {
                      "get": {
                        "responses": {
                          "200": {
                            "description":"ok",
                            "content": {"application/json": {"schema": {"type":"object"}}}
                          }
                        }
                      }
                    }
                  }
                }"#,
            )
            .expect(2)
            .create_async()
            .await;

        let _unauthorized = server
            .mock("GET", "/health")
            .match_header("authorization", "Bearer old-token")
            .with_status(401)
            .with_body("Unauthorized")
            .expect(1)
            .create_async()
            .await;

        let _refresh = server
            .mock("POST", "/token")
            .match_body(mockito::Matcher::Regex(
                "grant_type=refresh_token".to_string(),
            ))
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
            .expect(1)
            .create_async()
            .await;

        let _success = server
            .mock("GET", "/health")
            .match_header("authorization", "Bearer new-token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"status":"ok"}"#)
            .expect(1)
            .create_async()
            .await;

        let mut profile = Profile::new("old-token".to_string(), crate::auth::AuthType::OAuth);
        profile.oauth = Some(crate::auth::OAuthProfile {
            token_endpoint: Some(token_endpoint),
            refresh_token: Some("refresh-1".to_string()),
            access_token: Some("old-token".to_string()),
            token_type: Some("Bearer".to_string()),
            oauth_flow: Some(crate::auth::OAuthFlow::AuthorizationCode),
            ..Default::default()
        });

        let adapter = OpenAPIAdapter::new()
            .with_auth(profile)
            .with_schema_url_override(Some(schema_url));
        let result = adapter
            .execute(&server.url(), "get:/health", HashMap::new())
            .await
            .unwrap();
        assert_eq!(result.data["status"], "ok");
    }
}
