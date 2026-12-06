//! CLI wrapper around [`uxc_client::graphql::GraphQLAdapter`] injecting UXC's
//! disk-backed OAuth handle and schema cache.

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

pub use uxc_client::graphql::PreparedGraphQLOperation;

pub struct GraphQLAdapter {
    inner: uxc_client::graphql::GraphQLAdapter,
}

impl GraphQLAdapter {
    pub fn new() -> Self {
        Self {
            inner: uxc_client::graphql::GraphQLAdapter::new().with_auth_handle(disk_auth_handle()),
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

    pub fn with_refresh_schema(mut self, refresh: bool) -> Self {
        self.inner = self.inner.with_refresh_schema(refresh);
        self
    }

    pub fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.inner = self.inner.with_timeout(timeout);
        self
    }

    pub async fn prepare_operation(
        &self,
        url: &str,
        operation: &str,
        args: HashMap<String, Value>,
    ) -> Result<PreparedGraphQLOperation> {
        self.inner
            .prepare_operation(url, operation, args)
            .await
            .map_err(map_client_adapter_error)
    }
}

impl Default for GraphQLAdapter {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Adapter for GraphQLAdapter {
    fn protocol_type(&self) -> ProtocolType {
        ProtocolType::GraphQL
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
    async fn fetch_schema_with_oauth_refreshes_before_request() {
        let mut server = mockito::Server::new_async().await;
        let token_endpoint = format!("{}/token", server.url());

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

        let _schema = server
            .mock("POST", "/")
            .match_header("authorization", "Bearer new-token")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "data": {
                        "__schema": {
                            "queryType": {"name":"Query","fields":[]},
                            "mutationType": null,
                            "subscriptionType": null,
                            "types": []
                        }
                    }
                }"#,
            )
            .expect(1)
            .create_async()
            .await;

        let mut profile =
            crate::auth::Profile::new("old-token".to_string(), crate::auth::AuthType::OAuth);
        profile.oauth = Some(crate::auth::OAuthProfile {
            token_endpoint: Some(token_endpoint),
            refresh_token: Some("refresh-1".to_string()),
            access_token: Some("old-token".to_string()),
            token_type: Some("Bearer".to_string()),
            expires_at: Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64
                    + 30,
            ),
            oauth_flow: Some(crate::auth::OAuthFlow::AuthorizationCode),
            ..Default::default()
        });

        let adapter = GraphQLAdapter::new().with_auth(profile);
        let schema = adapter.fetch_schema(&server.url()).await.unwrap();
        assert!(schema.get("data").is_some());
    }
}
