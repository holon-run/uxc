//! JSON-RPC adapter with OpenRPC-based discovery.
//!
//! This adapter intentionally prioritizes discoverable JSON-RPC services:
//! - `rpc.discover` (OpenRPC service discovery)
//! - static OpenRPC documents (`openrpc.json`)

use crate::adapter::{
    ExecutionMetadata, ExecutionResult, Operation, OperationDetail, Parameter, ProtocolAdapter,
    ProtocolType,
};
use crate::auth::{ActiveAuthSnapshot, AdapterAuthState};
use crate::cache::{SchemaCache, SchemaCacheResult};
use crate::error::AdapterError;
use crate::http::{HttpTransport, OutboundRejection};
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, info};
use uxc_mcp::auth_handle::HttpAuthHandle;
use uxc_mcp::profile::Profile;
use uxc_mcp::ManagedCredentials;

#[derive(Clone)]
struct ResolvedOpenRpc {
    rpc_url: String,
    schema: Value,
}

pub struct JsonRpcAdapter {
    transport: HttpTransport,
    cache: Option<Arc<dyn SchemaCache>>,
    auth: AdapterAuthState,
    force_refresh_schema: bool,
    schema_url_override: Option<String>,
    discovered: Arc<RwLock<HashMap<String, ResolvedOpenRpc>>>,
    next_id: Arc<Mutex<i64>>,
    request_timeout: Option<Duration>,
}

impl JsonRpcAdapter {
    const OPENRPC_DOC_SUFFIX: &'static str = "/openrpc.json";
    const OPENRPC_WELL_KNOWN_SUFFIX: &'static str = "/.well-known/openrpc.json";

    pub fn new() -> Self {
        Self::with_transport(HttpTransport::legacy("JSON-RPC adapter"))
    }

    pub(crate) fn with_transport(transport: HttpTransport) -> Self {
        Self {
            transport,
            cache: None,
            auth: AdapterAuthState::new(),
            force_refresh_schema: false,
            schema_url_override: None,
            discovered: Arc::new(RwLock::new(HashMap::new())),
            next_id: Arc::new(Mutex::new(1)),
            request_timeout: None,
        }
    }

    pub fn with_cache(mut self, cache: Arc<dyn SchemaCache>) -> Self {
        self.cache = Some(cache);
        self
    }

    pub fn with_auth(mut self, profile: Profile) -> Self {
        self.auth.set_profile(profile);
        self
    }

    pub fn with_auth_handle(mut self, handle: Arc<dyn HttpAuthHandle>) -> Self {
        self.auth.set_auth_handle(handle);
        self
    }

    pub fn with_managed_credentials(mut self, credentials: ManagedCredentials) -> Self {
        self.auth.set_managed_credentials(credentials);
        self
    }

    pub(crate) fn observed_secrets(&self) -> Vec<String> {
        self.auth.observed_secrets()
    }

    pub fn with_refresh_schema(mut self, refresh: bool) -> Self {
        self.force_refresh_schema = refresh;
        self
    }

    pub fn with_schema_url_override(mut self, schema_url: Option<String>) -> Self {
        self.schema_url_override = schema_url;
        self
    }

    pub fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.request_timeout = timeout;
        self
    }

    fn request_timeout_or(&self, default: Duration) -> Duration {
        self.request_timeout.unwrap_or(default)
    }

    async fn send_with_oauth_retry<F>(
        &self,
        endpoint_hint: &str,
        build_request: F,
    ) -> Result<reqwest::Response>
    where
        F: Fn(&ActiveAuthSnapshot) -> Result<reqwest::RequestBuilder>,
    {
        self.auth
            .send_with_auth_retry(&self.transport, endpoint_hint, build_request)
            .await
    }

    fn normalized_url(url: &str) -> String {
        url.trim_end_matches('/').to_string()
    }

    fn is_http_url(url: &str) -> bool {
        let lower = url.to_ascii_lowercase();
        lower.starts_with("http://") || lower.starts_with("https://")
    }

    fn is_openrpc_document(body: &Value) -> bool {
        body.get("openrpc").and_then(|v| v.as_str()).is_some()
            && body.get("methods").and_then(|v| v.as_array()).is_some()
    }

    fn schema_candidates(url: &str) -> Vec<String> {
        let normalized = Self::normalized_url(url);
        if normalized.ends_with(Self::OPENRPC_DOC_SUFFIX)
            || normalized.ends_with(Self::OPENRPC_WELL_KNOWN_SUFFIX)
        {
            return vec![normalized];
        }

        let mut candidates = vec![
            format!("{}{}", normalized, Self::OPENRPC_DOC_SUFFIX),
            format!("{}{}", normalized, Self::OPENRPC_WELL_KNOWN_SUFFIX),
        ];
        candidates.sort();
        candidates.dedup();
        candidates
    }

    fn parse_schema_file_path(schema_url: &str) -> Result<Option<PathBuf>> {
        let path_like = Path::new(schema_url);
        if path_like.is_absolute() || schema_url.starts_with("./") || schema_url.starts_with("../")
        {
            return Ok(Some(path_like.to_path_buf()));
        }

        let treat_as_url = schema_url.contains("://")
            || schema_url.starts_with("file:")
            || schema_url.starts_with("http:")
            || schema_url.starts_with("https:");
        if !treat_as_url {
            return Ok(Some(path_like.to_path_buf()));
        }

        let parsed = url::Url::parse(schema_url).with_context(|| {
            format!("Invalid schema URL '{}': expected a valid URL", schema_url)
        })?;
        if parsed.scheme() == "file" {
            let path = parsed.to_file_path().map_err(|_| {
                AdapterError::SchemaRetrievalFailed(format!(
                    "Invalid file schema URL '{}': must be a valid local file path",
                    schema_url
                ))
            })?;
            return Ok(Some(path));
        }
        Ok(None)
    }

    async fn load_schema_document(&self, schema_url: &str) -> Result<Value> {
        if let Some(path) = Self::parse_schema_file_path(schema_url)? {
            let body = tokio::fs::read_to_string(&path).await.with_context(|| {
                format!("Failed to read OpenRPC schema file '{}'", path.display())
            })?;
            return serde_json::from_str(&body).with_context(|| {
                format!(
                    "Failed to parse OpenRPC schema from local file '{}'",
                    path.display()
                )
            });
        }

        let response = self
            .send_with_oauth_retry(schema_url, |auth| {
                let resolved = auth.resolve_request_auth("GET", schema_url, false)?;
                let req = self
                    .transport
                    .client()
                    .get(&resolved.url)
                    .timeout(self.request_timeout_or(Duration::from_secs(5)))
                    .header("Accept", "application/json");
                Ok(AdapterAuthState::apply_resolved_headers(req, &resolved))
            })
            .await
            .with_context(|| format!("Failed to retrieve OpenRPC schema from '{}'", schema_url))?;

        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!(
                "Failed to retrieve OpenRPC schema from '{}': {} - {}",
                schema_url,
                status,
                body
            );
        }

        serde_json::from_str(&body)
            .with_context(|| format!("Failed to parse OpenRPC schema from '{}'", schema_url))
    }

    fn schema_type_hint(schema: &Value) -> String {
        if let Some(type_name) = schema.get("type").and_then(|t| t.as_str()) {
            return type_name.to_string();
        }
        if schema.get("properties").is_some()
            || schema.get("allOf").is_some()
            || schema.get("oneOf").is_some()
            || schema.get("anyOf").is_some()
        {
            return "object".to_string();
        }
        if schema.get("items").is_some() {
            return "array".to_string();
        }
        "unknown".to_string()
    }

    fn parse_parameters(method: &Value) -> Vec<Parameter> {
        method
            .get("params")
            .and_then(|v| v.as_array())
            .map(|params| {
                params
                    .iter()
                    .filter_map(|param| {
                        let name = param.get("name").and_then(|v| v.as_str())?;
                        let param_type = param
                            .get("schema")
                            .map(Self::schema_type_hint)
                            .unwrap_or_else(|| "unknown".to_string());
                        let required = param
                            .get("required")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let description = param
                            .get("description")
                            .or_else(|| param.get("summary"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());

                        Some(Parameter {
                            name: name.to_string(),
                            param_type,
                            required,
                            description,
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    }

    fn parse_return_type(method: &Value) -> Option<String> {
        let result = method.get("result")?;

        if let Some(schema) = result.get("schema") {
            return Some(Self::schema_type_hint(schema));
        }

        if let Some(name) = result.get("name").and_then(|v| v.as_str()) {
            return Some(name.to_string());
        }

        Some("unknown".to_string())
    }

    fn method_description(method: &Value) -> Option<String> {
        method
            .get("description")
            .or_else(|| method.get("summary"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }

    fn method_to_operation(method: &Value) -> Option<Operation> {
        let method_name = method.get("name").and_then(|v| v.as_str())?;
        Some(Operation {
            operation_id: method_name.to_string(),
            display_name: method_name.to_string(),
            description: Self::method_description(method),
            parameters: Self::parse_parameters(method),
            return_type: Self::parse_return_type(method),
        })
    }

    fn find_method<'a>(schema: &'a Value, operation: &str) -> Option<&'a Value> {
        schema
            .get("methods")
            .and_then(|v| v.as_array())
            .and_then(|methods| {
                methods.iter().find(|method| {
                    method
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(|name| name == operation)
                        .unwrap_or(false)
                })
            })
    }

    fn build_operation_input_schema(method: &Value) -> Value {
        let mut schema = Map::new();
        schema.insert(
            "kind".to_string(),
            Value::String("openrpc_method".to_string()),
        );
        schema.insert(
            "paramStructure".to_string(),
            method
                .get("paramStructure")
                .cloned()
                .unwrap_or_else(|| Value::String("either".to_string())),
        );
        schema.insert(
            "params".to_string(),
            method
                .get("params")
                .cloned()
                .unwrap_or_else(|| Value::Array(Vec::new())),
        );
        schema.insert(
            "result".to_string(),
            method.get("result").cloned().unwrap_or(Value::Null),
        );
        Value::Object(schema)
    }

    fn ordered_parameter_specs(method: &Value) -> Vec<(String, bool)> {
        method
            .get("params")
            .and_then(|v| v.as_array())
            .map(|params| {
                params
                    .iter()
                    .filter_map(|param| {
                        let name = param.get("name").and_then(|v| v.as_str())?;
                        let required = param
                            .get("required")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        Some((name.to_string(), required))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    }

    fn build_positional_params(
        ordered_specs: &[(String, bool)],
        args: &HashMap<String, Value>,
    ) -> Result<Option<Value>> {
        if ordered_specs.is_empty() {
            return Ok(None);
        }

        for (name, required) in ordered_specs {
            if *required && !args.contains_key(name) {
                return Err(AdapterError::InvalidArguments(format!(
                    "Missing required parameter: {}",
                    name
                ))
                .into());
            }
        }

        let mut last_used_index = None;
        for (idx, (name, _)) in ordered_specs.iter().enumerate() {
            if args.contains_key(name) {
                last_used_index = Some(idx);
            }
        }

        let Some(last_used_index) = last_used_index else {
            return Ok(None);
        };

        let mut items = Vec::new();
        for (name, required) in ordered_specs.iter().take(last_used_index + 1) {
            match args.get(name) {
                Some(value) => items.push(value.clone()),
                None if *required => {
                    return Err(AdapterError::InvalidArguments(format!(
                        "Missing required parameter: {}",
                        name
                    ))
                    .into())
                }
                None => items.push(Value::Null),
            }
        }

        Ok(Some(Value::Array(items)))
    }

    fn build_params(method: &Value, args: &HashMap<String, Value>) -> Result<Option<Value>> {
        let ordered_specs = Self::ordered_parameter_specs(method);
        let known: HashSet<&str> = ordered_specs
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        let has_unknown = args.keys().any(|key| !known.contains(key.as_str()));

        if args.is_empty() {
            for (name, required) in &ordered_specs {
                if *required {
                    return Err(AdapterError::InvalidArguments(format!(
                        "Missing required parameter: {}",
                        name
                    ))
                    .into());
                }
            }
            return Ok(None);
        }

        let structure = method
            .get("paramStructure")
            .and_then(|v| v.as_str())
            .unwrap_or("either");

        match structure {
            "by-name" => Ok(Some(Value::Object(args.clone().into_iter().collect()))),
            "by-position" => {
                if has_unknown {
                    return Ok(Some(Value::Object(args.clone().into_iter().collect())));
                }
                if let Some(positional) = Self::build_positional_params(&ordered_specs, args)? {
                    Ok(Some(positional))
                } else {
                    Ok(Some(Value::Object(args.clone().into_iter().collect())))
                }
            }
            _ => {
                if has_unknown {
                    return Ok(Some(Value::Object(args.clone().into_iter().collect())));
                }
                if let Some(positional) = Self::build_positional_params(&ordered_specs, args)? {
                    return Ok(Some(positional));
                }
                Ok(Some(Value::Object(args.clone().into_iter().collect())))
            }
        }
    }

    fn strip_suffix(url: &str, suffix: &str) -> Option<String> {
        url.strip_suffix(suffix)
            .map(|stripped| stripped.trim_end_matches('/').to_string())
    }

    fn default_rpc_url(input_url: &str, schema_url: &str) -> String {
        let normalized_input = Self::normalized_url(input_url);

        if let Some(base) = Self::strip_suffix(&normalized_input, Self::OPENRPC_WELL_KNOWN_SUFFIX) {
            if !base.is_empty() {
                return base;
            }
        }

        if let Some(base) = Self::strip_suffix(&normalized_input, Self::OPENRPC_DOC_SUFFIX) {
            if !base.is_empty() {
                return base;
            }
        }

        if let Some(base) = Self::strip_suffix(schema_url, Self::OPENRPC_WELL_KNOWN_SUFFIX) {
            if !base.is_empty() {
                return base;
            }
        }

        if let Some(base) = Self::strip_suffix(schema_url, Self::OPENRPC_DOC_SUFFIX) {
            if !base.is_empty() {
                return base;
            }
        }

        normalized_input
    }

    fn resolve_rpc_url_from_openrpc(schema: &Value, schema_url: &str, input_url: &str) -> String {
        if let Some(server_url) = schema
            .get("servers")
            .and_then(|v| v.as_array())
            .and_then(|servers| servers.first())
            .and_then(|server| server.get("url"))
            .and_then(|url| url.as_str())
        {
            if let Ok(parsed) = url::Url::parse(server_url) {
                if parsed.scheme() == "http" || parsed.scheme() == "https" {
                    return server_url.to_string();
                }
            }

            if let Ok(base) = url::Url::parse(schema_url) {
                if let Ok(joined) = base.join(server_url) {
                    return joined.to_string();
                }
            }

            if let Ok(base) = url::Url::parse(input_url) {
                if let Ok(joined) = base.join(server_url) {
                    return joined.to_string();
                }
            }
        }

        Self::default_rpc_url(input_url, schema_url)
    }

    async fn discover_via_rpc_discover(&self, url: &str) -> Result<Option<ResolvedOpenRpc>> {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "rpc.discover",
            "params": []
        });

        let response = match self
            .send_with_oauth_retry(url, |auth| {
                let resolved = auth.resolve_request_auth("POST", url, false)?;
                let req = self
                    .transport
                    .client()
                    .post(&resolved.url)
                    .timeout(self.request_timeout_or(Duration::from_secs(3)))
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .json(&request);
                Ok(AdapterAuthState::apply_resolved_headers(req, &resolved))
            })
            .await
        {
            Ok(response) => response,
            Err(err) if OutboundRejection::find(&err).is_some() => return Err(err),
            Err(_) => return Ok(None),
        };

        if !response.status().is_success() {
            return Ok(None);
        }

        let body = match response.json::<Value>().await {
            Ok(body) => body,
            Err(_) => return Ok(None),
        };

        let Some(result) = body.get("result") else {
            return Ok(None);
        };

        if body.get("error").is_some() || !Self::is_openrpc_document(result) {
            return Ok(None);
        }

        Ok(Some(ResolvedOpenRpc {
            rpc_url: url.to_string(),
            schema: result.clone(),
        }))
    }

    async fn discover_via_schema_urls(
        &self,
        url: &str,
        candidates: Vec<String>,
    ) -> Result<Option<ResolvedOpenRpc>> {
        for schema_url in candidates {
            let response = match self
                .send_with_oauth_retry(&schema_url, |auth| {
                    let resolved = auth.resolve_request_auth("GET", &schema_url, false)?;
                    let req = self
                        .transport
                        .client()
                        .get(&resolved.url)
                        .timeout(self.request_timeout_or(Duration::from_secs(3)))
                        .header("Accept", "application/json");
                    Ok(AdapterAuthState::apply_resolved_headers(req, &resolved))
                })
                .await
            {
                Ok(response) => response,
                Err(err) if OutboundRejection::find(&err).is_some() => return Err(err),
                Err(_) => continue,
            };

            if !response.status().is_success() {
                continue;
            }

            let body = match response.json::<Value>().await {
                Ok(body) => body,
                Err(_) => continue,
            };

            if !Self::is_openrpc_document(&body) {
                continue;
            }

            let rpc_url = Self::resolve_rpc_url_from_openrpc(&body, &schema_url, url);
            return Ok(Some(ResolvedOpenRpc {
                rpc_url,
                schema: body,
            }));
        }

        Ok(None)
    }

    async fn discover_openrpc(&self, url: &str) -> Result<Option<ResolvedOpenRpc>> {
        if !Self::is_http_url(url) && self.schema_url_override.is_none() {
            return Ok(None);
        }

        let normalized = Self::normalized_url(url);

        {
            let cache = self.discovered.read().await;
            if let Some(found) = cache.get(&normalized) {
                return Ok(Some(found.clone()));
            }
        }

        let discovered = if let Some(schema_url) = &self.schema_url_override {
            let body = self.load_schema_document(schema_url).await?;
            if !Self::is_openrpc_document(&body) {
                return Ok(None);
            }
            Some(ResolvedOpenRpc {
                rpc_url: Self::resolve_rpc_url_from_openrpc(&body, schema_url, &normalized),
                schema: body,
            })
        } else if let Some(found) = self.discover_via_rpc_discover(&normalized).await? {
            Some(found)
        } else {
            self.discover_via_schema_urls(&normalized, Self::schema_candidates(&normalized))
                .await?
        };

        if let Some(found) = discovered {
            let mut cache = self.discovered.write().await;
            cache.insert(normalized, found.clone());
            return Ok(Some(found));
        }

        Ok(None)
    }

    async fn resolve_rpc_url(&self, url: &str) -> Result<String> {
        let normalized = Self::normalized_url(url);

        {
            let cache = self.discovered.read().await;
            if let Some(found) = cache.get(&normalized) {
                return Ok(found.rpc_url.clone());
            }
        }

        if let Some(found) = self.discover_openrpc(&normalized).await? {
            return Ok(found.rpc_url);
        }

        Ok(Self::default_rpc_url(&normalized, &normalized))
    }

    async fn next_request_id(&self) -> i64 {
        let mut next = self.next_id.lock().await;
        let id = *next;
        *next += 1;
        id
    }

    async fn execute_jsonrpc(
        &self,
        rpc_url: &str,
        operation: &str,
        params: Option<Value>,
    ) -> Result<Value> {
        let mut request = Map::new();
        request.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
        request.insert(
            "id".to_string(),
            Value::Number(serde_json::Number::from(self.next_request_id().await)),
        );
        request.insert("method".to_string(), Value::String(operation.to_string()));
        if let Some(params) = params {
            request.insert("params".to_string(), params);
        }

        let response = self
            .send_with_oauth_retry(rpc_url, |auth| {
                let resolved = auth.resolve_request_auth("POST", rpc_url, false)?;
                let req = self
                    .transport
                    .client()
                    .post(&resolved.url)
                    .timeout(self.request_timeout_or(Duration::from_secs(30)))
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .json(&request);
                Ok(AdapterAuthState::apply_resolved_headers(req, &resolved))
            })
            .await
            .context("Failed to send JSON-RPC request")?;

        let status = response.status();
        let body_text = response.text().await.unwrap_or_default();

        if !status.is_success() {
            return Err(AdapterError::HttpError {
                status_code: status.as_u16(),
                message: format!(
                    "JSON-RPC server returned HTTP error: {} - {}",
                    status, body_text
                ),
            }
            .into());
        }

        let body: Value = serde_json::from_str(&body_text)
            .with_context(|| format!("Failed to parse JSON-RPC response: {}", body_text))?;

        if body.is_array() {
            bail!("JSON-RPC batch responses are not supported in this command");
        }

        let Some(obj) = body.as_object() else {
            bail!("Invalid JSON-RPC response: expected object");
        };

        if let Some(err) = obj.get("error").and_then(|v| v.as_object()) {
            let code = err
                .get("code")
                .and_then(|v| v.as_i64())
                .map(|n| n.to_string())
                .unwrap_or_else(|| "unknown".to_string());
            let message = err
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown JSON-RPC error");
            let data = err.get("data").cloned().unwrap_or(Value::Null);

            if data.is_null() {
                bail!("JSON-RPC error {}: {}", code, message);
            }
            bail!("JSON-RPC error {}: {} (data: {})", code, message, data);
        }

        obj.get("result")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Invalid JSON-RPC response: missing result field"))
    }
}

impl Default for JsonRpcAdapter {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ProtocolAdapter for JsonRpcAdapter {
    fn protocol_type(&self) -> ProtocolType {
        ProtocolType::JsonRpc
    }

    async fn can_handle(&self, url: &str) -> Result<bool> {
        Ok(self.discover_openrpc(url).await?.is_some())
    }

    async fn fetch_schema(&self, url: &str) -> Result<Value> {
        let normalized = Self::normalized_url(url);

        {
            let discovered = self.discovered.read().await;
            if let Some(found) = discovered.get(&normalized) {
                return Ok(found.schema.clone());
            }
        }

        if !self.force_refresh_schema {
            if let Some(cache) = &self.cache {
                match cache.get(url)? {
                    SchemaCacheResult::Hit(schema) => {
                        debug!("JSON-RPC cache hit for: {}", url);
                        return Ok(schema);
                    }
                    SchemaCacheResult::Bypassed => {
                        debug!("JSON-RPC cache bypassed for: {}", url);
                    }
                    SchemaCacheResult::Miss => {
                        debug!("JSON-RPC cache miss for: {}", url);
                    }
                }
            }
        }

        let discovered = self.discover_openrpc(url).await?.ok_or_else(|| {
            AdapterError::SchemaRetrievalFailed(format!("OpenRPC schema not found for {}", url))
        })?;

        if let Some(cache) = &self.cache {
            if let Err(e) = cache.put(url, &discovered.schema) {
                debug!("Failed to cache JSON-RPC schema: {}", e);
            } else {
                info!("Cached JSON-RPC schema for: {}", url);
            }
        }

        Ok(discovered.schema)
    }

    async fn list_operations(&self, url: &str) -> Result<Vec<Operation>> {
        let schema = self.fetch_schema(url).await?;

        let methods = schema
            .get("methods")
            .and_then(|v| v.as_array())
            .ok_or_else(|| {
                AdapterError::SchemaRetrievalFailed("OpenRPC schema missing methods".to_string())
            })?;

        Ok(methods
            .iter()
            .filter_map(Self::method_to_operation)
            .collect::<Vec<_>>())
    }

    async fn describe_operation(&self, url: &str, operation: &str) -> Result<OperationDetail> {
        let schema = self.fetch_schema(url).await?;
        let method = Self::find_method(&schema, operation)
            .ok_or_else(|| AdapterError::OperationNotFound(operation.to_string()))?;

        Ok(OperationDetail {
            operation_id: operation.to_string(),
            display_name: operation.to_string(),
            description: Self::method_description(method),
            parameters: Self::parse_parameters(method),
            return_type: Self::parse_return_type(method),
            input_schema: Some(Self::build_operation_input_schema(method)),
        })
    }

    async fn execute(
        &self,
        url: &str,
        operation: &str,
        args: HashMap<String, Value>,
    ) -> Result<ExecutionResult> {
        let start = std::time::Instant::now();
        let schema = self.fetch_schema(url).await?;
        let method = Self::find_method(&schema, operation)
            .ok_or_else(|| AdapterError::OperationNotFound(operation.to_string()))?;

        let params = Self::build_params(method, &args)?;
        let rpc_url = self.resolve_rpc_url(url).await?;
        let data = self.execute_jsonrpc(&rpc_url, operation, params).await?;

        Ok(ExecutionResult {
            data,
            metadata: ExecutionMetadata {
                duration_ms: start.elapsed().as_millis() as u64,
                operation: operation.to_string(),
                response_status_code: None,
                response_headers: HashMap::new(),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn openrpc_schema_with_structure(structure: &str) -> Value {
        json!({
            "openrpc": "1.3.2",
            "methods": [
                {
                    "name": "subtract",
                    "paramStructure": structure,
                    "params": [
                        {
                            "name": "minuend",
                            "required": true,
                            "schema": { "type": "number" }
                        },
                        {
                            "name": "subtrahend",
                            "required": true,
                            "schema": { "type": "number" }
                        }
                    ],
                    "result": {
                        "name": "difference",
                        "schema": { "type": "number" }
                    }
                }
            ]
        })
    }

    #[test]
    fn build_params_prefers_positional_for_either() {
        let schema = openrpc_schema_with_structure("either");
        let method = JsonRpcAdapter::find_method(&schema, "subtract").unwrap();

        let mut args = HashMap::new();
        args.insert("minuend".to_string(), json!(42));
        args.insert("subtrahend".to_string(), json!(23));

        let params = JsonRpcAdapter::build_params(method, &args).unwrap();
        assert_eq!(params, Some(json!([42, 23])));
    }

    #[test]
    fn build_params_uses_object_for_by_name() {
        let schema = openrpc_schema_with_structure("by-name");
        let method = JsonRpcAdapter::find_method(&schema, "subtract").unwrap();

        let mut args = HashMap::new();
        args.insert("minuend".to_string(), json!(42));
        args.insert("subtrahend".to_string(), json!(23));

        let params = JsonRpcAdapter::build_params(method, &args).unwrap();
        assert_eq!(params, Some(json!({"minuend": 42, "subtrahend": 23})));
    }

    #[test]
    fn build_params_uses_object_when_unknown_fields_would_be_dropped() {
        let schema = openrpc_schema_with_structure("either");
        let method = JsonRpcAdapter::find_method(&schema, "subtract").unwrap();

        let mut args = HashMap::new();
        args.insert("minuend".to_string(), json!(42));
        args.insert("subtrahend".to_string(), json!(23));
        args.insert("trace_id".to_string(), json!("abc"));

        let params = JsonRpcAdapter::build_params(method, &args).unwrap();
        assert_eq!(
            params,
            Some(json!({"minuend": 42, "subtrahend": 23, "trace_id": "abc"}))
        );
    }

    #[test]
    fn default_rpc_url_trims_openrpc_suffix() {
        assert_eq!(
            JsonRpcAdapter::default_rpc_url(
                "https://example.com/openrpc.json",
                "https://example.com/openrpc.json"
            ),
            "https://example.com"
        );
        assert_eq!(
            JsonRpcAdapter::default_rpc_url(
                "https://example.com/.well-known/openrpc.json",
                "https://example.com/.well-known/openrpc.json"
            ),
            "https://example.com"
        );
    }

    #[tokio::test]
    async fn schema_url_override_supports_remote_openrpc_document() {
        let mut schema_server = mockito::Server::new_async().await;
        let _schema = schema_server
            .mock("GET", "/openrpc.json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                  "openrpc":"1.2.6",
                  "info":{"title":"ethereum","version":"1.0.0"},
                  "methods":[{"name":"eth_blockNumber","params":[],"result":{"name":"blockNumber","schema":{"type":"string"}}}]
                }"#,
            )
            .create_async()
            .await;

        let adapter = JsonRpcAdapter::new()
            .with_schema_url_override(Some(format!("{}/openrpc.json", schema_server.url())));
        let result = adapter
            .fetch_schema("https://ethereum.example")
            .await
            .unwrap();
        assert_eq!(result["methods"][0]["name"], "eth_blockNumber");
    }

    #[tokio::test]
    async fn schema_url_override_supports_local_openrpc_file() {
        let schema_dir = tempfile::tempdir().expect("tempdir");
        let schema_path = schema_dir.path().join("openrpc.json");
        std::fs::write(
            &schema_path,
            r#"{
              "openrpc":"1.2.6",
              "info":{"title":"ethereum","version":"1.0.0"},
              "methods":[{"name":"eth_chainId","params":[],"result":{"name":"chainId","schema":{"type":"string"}}}]
            }"#,
        )
        .expect("write schema");

        let adapter =
            JsonRpcAdapter::new().with_schema_url_override(Some(schema_path.display().to_string()));
        let result = adapter
            .fetch_schema("https://ethereum.example")
            .await
            .unwrap();
        assert_eq!(result["methods"][0]["name"], "eth_chainId");
    }

    #[tokio::test]
    async fn execute_with_managed_credentials_401_refreshes_and_retries() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use uxc_mcp::{CredentialError, CredentialProvider};

        struct RotatingProvider {
            calls: AtomicUsize,
        }

        #[async_trait]
        impl CredentialProvider for RotatingProvider {
            async fn credentials(
                &self,
            ) -> std::result::Result<ManagedCredentials, CredentialError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n < 2 {
                    Ok(ManagedCredentials::bearer("old-token"))
                } else {
                    Ok(ManagedCredentials::bearer("new-token"))
                }
            }

            async fn on_refresh(
                &self,
                _credentials: &ManagedCredentials,
            ) -> std::result::Result<(), CredentialError> {
                Ok(())
            }
        }

        let mut server = mockito::Server::new_async().await;

        let _discover = server
            .mock("POST", "/")
            .match_header("authorization", "Bearer old-token")
            .match_body(mockito::Matcher::Regex(
                "\"method\":\"rpc.discover\"".to_string(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                    "jsonrpc":"2.0",
                    "id":1,
                    "result":{
                        "openrpc":"1.3.2",
                        "methods":[{"name":"health","params":[],"result":{"name":"result"}}]
                    }
                }"#,
            )
            .expect(1)
            .create_async()
            .await;

        let _unauthorized = server
            .mock("POST", "/")
            .match_header("authorization", "Bearer old-token")
            .match_body(mockito::Matcher::Regex("\"method\":\"health\"".to_string()))
            .with_status(401)
            .with_body("Unauthorized")
            .expect(1)
            .create_async()
            .await;

        let _success = server
            .mock("POST", "/")
            .match_header("authorization", "Bearer new-token")
            .match_body(mockito::Matcher::Regex("\"method\":\"health\"".to_string()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":2,"result":{"status":"ok"}}"#)
            .expect(1)
            .create_async()
            .await;

        let adapter = JsonRpcAdapter::new().with_managed_credentials(
            ManagedCredentials::default().with_provider(RotatingProvider {
                calls: AtomicUsize::new(0),
            }),
        );
        let result = adapter
            .execute(&server.url(), "health", HashMap::new())
            .await
            .unwrap();
        assert_eq!(result.data["status"], "ok");
    }
}
