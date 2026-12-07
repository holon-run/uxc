//! Authentication profile data types and pure request-auth resolution.
//!
//! This module hosts the serializable credential model (`Profile` and its
//! supporting types) plus the pure helpers that turn a profile into request
//! headers, query parameters, and signed URLs. It intentionally contains no
//! disk persistence or session logic so the embedded MCP kernel can depend on
//! it without pulling in the full CLI auth stack.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value as JsonValue};
use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

pub const PRIMARY_SECRET_FIELD: &str = "secret";

/// Field names that basic-auth transports resolve as the effective password
/// secret (mirrors `resolve_email_imap_idle_runtime_config`).
pub const BASIC_PASSWORD_FIELD_NAMES: [&str; 2] = ["password", "app_password"];

/// Authentication type.
#[derive(Debug, Clone, PartialEq, Eq)]

pub enum AuthType {
    /// Bearer token authentication
    Bearer,
    /// API key authentication
    ApiKey,
    /// Basic authentication
    Basic,
    /// OAuth2 authentication
    OAuth,
}

impl serde::Serialize for AuthType {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let s = match self {
            AuthType::Bearer => "bearer",
            AuthType::ApiKey => "api_key",
            AuthType::Basic => "basic",
            AuthType::OAuth => "oauth",
        };
        serializer.serialize_str(s)
    }
}

impl<'de> serde::Deserialize<'de> for AuthType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.to_lowercase().as_str() {
            "bearer" => Ok(AuthType::Bearer),
            "api_key" => Ok(AuthType::ApiKey),
            "basic" => Ok(AuthType::Basic),
            "oauth" => Ok(AuthType::OAuth),
            _ => Err(serde::de::Error::custom(format!(
                "Invalid auth type: {}. Valid values: bearer, api_key, basic, oauth",
                s
            ))),
        }
    }
}

impl Default for AuthType {
    #[allow(clippy::derivable_impls)]
    fn default() -> Self {
        Self::Bearer
    }
}

impl std::fmt::Display for AuthType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthType::Bearer => write!(f, "bearer"),
            AuthType::ApiKey => write!(f, "api_key"),
            AuthType::Basic => write!(f, "basic"),
            AuthType::OAuth => write!(f, "oauth"),
        }
    }
}

impl std::str::FromStr for AuthType {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "bearer" => Ok(AuthType::Bearer),
            "api_key" => Ok(AuthType::ApiKey),
            "basic" => Ok(AuthType::Basic),
            "oauth" => Ok(AuthType::OAuth),
            _ => anyhow::bail!(
                "Invalid auth type: {}. Valid values: bearer, api_key, basic, oauth",
                s
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum OAuthFlow {
    #[serde(rename = "device_code")]
    DeviceCode,
    #[serde(rename = "authorization_code")]
    AuthorizationCode,
    #[serde(rename = "client_credentials")]
    ClientCredentials,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OAuthProfile {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_issuer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_registration_issuer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_metadata_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization_server: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_authorization_endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_flow: Option<OAuthFlow>,
}

pub fn default_bootstrap_refresh_skew_seconds() -> i64 {
    60
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenBootstrapConfig {
    pub token_endpoint: String,
    pub request_json: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<AuthHeader>,
    pub access_token_pointer: String,
    pub expires_in_pointer: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_type_pointer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub success_code_pointer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub success_code_value: Option<String>,
    #[serde(default = "default_bootstrap_refresh_skew_seconds")]
    pub refresh_skew_seconds: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct TokenBootstrapState {
    pub access_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

/// Secret source for non-OAuth credentials.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SecretSource {
    Literal { value: String },
    Env { key: String },
    Op { reference: String },
}

impl SecretSource {
    pub fn kind(&self) -> &'static str {
        match self {
            SecretSource::Literal { .. } => "literal",
            SecretSource::Env { .. } => "env",
            SecretSource::Op { .. } => "op",
        }
    }

    fn resolve(&self, credential_name: Option<&str>) -> Result<String> {
        match self {
            SecretSource::Literal { value } => Ok(value.clone()),
            SecretSource::Env { key } => std::env::var(key).map_err(|_| {
                anyhow::anyhow!(
                    "Credential '{}' expects env var '{}' but it is not set",
                    credential_name.unwrap_or("unknown"),
                    key
                )
            }),
            SecretSource::Op { reference } => resolve_op_secret(reference, credential_name),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SignerAlgorithm {
    HmacSha256,
    Ed25519,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JwtSignerAlgorithm {
    Es256,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SignerValuePlacement {
    Header,
    Query,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SignatureEncoding {
    Hex,
    Base64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TimestampUnit {
    Seconds,
    Milliseconds,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QueryCanonicalizationMode {
    PreserveOrder,
    SortByKey,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueryCanonicalization {
    pub mode: QueryCanonicalizationMode,
}

impl Default for QueryCanonicalization {
    fn default() -> Self {
        Self {
            mode: QueryCanonicalizationMode::PreserveOrder,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HmacQuerySignerConfig {
    pub algorithm: SignerAlgorithm,
    pub signing_field: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_placement: Option<SignerValuePlacement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_name: Option<String>,
    pub signature_param: String,
    pub signature_encoding: SignatureEncoding,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp_param: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp_unit: Option<TimestampUnit>,
    #[serde(default)]
    pub canonicalization: QueryCanonicalization,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Ed25519QuerySignerConfig {
    pub algorithm: SignerAlgorithm,
    pub signing_field: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_placement: Option<SignerValuePlacement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_name: Option<String>,
    pub signature_param: String,
    pub signature_encoding: SignatureEncoding,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp_param: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp_unit: Option<TimestampUnit>,
    #[serde(default)]
    pub canonicalization: QueryCanonicalization,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JwtTimeClaimValue {
    Now,
    NowPlusTtl,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JwtRequestClaimFormat {
    String,
    SingleElementArray,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct JwtBearerClaimsConfig {
    #[serde(default, rename = "static", skip_serializing_if = "HashMap::is_empty")]
    pub static_claims: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub from_fields: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub time: HashMap<String, JwtTimeClaimValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JwtRequestClaimConfig {
    pub name: String,
    pub format: JwtRequestClaimFormat,
    pub value_template: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JwtBearerSignerConfig {
    pub algorithm: JwtSignerAlgorithm,
    pub private_key_field: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header_typ: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header_kid_field: Option<String>,
    pub expires_in_seconds: u64,
    #[serde(default)]
    pub claims: JwtBearerClaimsConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_claim: Option<JwtRequestClaimConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthSignerConfig {
    HmacQueryV1(HmacQuerySignerConfig),
    Ed25519QueryV1(Ed25519QuerySignerConfig),
    JwtBearerV1(JwtBearerSignerConfig),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthRequestContext {
    pub method: String,
    pub url: String,
}

impl AuthRequestContext {
    pub fn new(method: &str, url: &str) -> Self {
        Self {
            method: method.to_ascii_uppercase(),
            url: url.to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthHeader {
    pub name: String,
    pub template: String,
}

impl AuthHeader {
    pub fn parse(spec: &str) -> Result<Self> {
        let Some((name, template)) = spec.split_once('=') else {
            anyhow::bail!(
                "Invalid --header '{}'. Expected format: <header-name>=<template>",
                spec
            );
        };
        Self::new(name, template)
    }

    pub fn new(name: &str, template: &str) -> Result<Self> {
        let normalized_name = validate_header_name(name)?;
        validate_header_template(template)?;
        Ok(Self {
            name: normalized_name,
            template: template.to_string(),
        })
    }

    pub fn requires_primary_secret(&self) -> bool {
        template_has_secret(&self.template)
    }

    pub fn render_value(&self, profile: &Profile) -> Result<String> {
        render_template(&self.template, profile, "auth header")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthQueryParam {
    pub name: String,
    pub template: String,
}

impl AuthQueryParam {
    pub fn parse(spec: &str) -> Result<Self> {
        let Some((name, template)) = spec.split_once('=') else {
            anyhow::bail!(
                "Invalid --query-param '{}'. Expected format: <query-param-name>=<template>",
                spec
            );
        };
        Self::new(name, template)
    }

    pub fn new(name: &str, template: &str) -> Result<Self> {
        let normalized_name = validate_query_param_name(name)?;
        validate_template(template)?;
        Ok(Self {
            name: normalized_name,
            template: template.to_string(),
        })
    }

    pub fn requires_primary_secret(&self) -> bool {
        template_has_secret(&self.template)
    }

    pub fn render_value(&self, profile: &Profile) -> Result<String> {
        render_template(&self.template, profile, "auth query param")
    }
}

/// Runtime authentication credential.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    /// Active API key/token used for request execution.
    #[serde(default)]
    pub api_key: String,

    /// Authentication type.
    #[serde(default)]
    pub auth_type: AuthType,

    /// Optional description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth: Option<OAuthProfile>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub bootstrap: Option<TokenBootstrapConfig>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub bootstrap_state: Option<TokenBootstrapState>,

    /// Runtime-only identifier.
    #[serde(skip)]
    pub name: Option<String>,

    /// Optional secret source for non-OAuth credentials.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret_source: Option<SecretSource>,

    /// Optional named secret fields for non-OAuth credentials.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub fields: HashMap<String, SecretSource>,

    /// Optional custom auth headers used by api_key auth type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_headers: Option<Vec<AuthHeader>>,

    /// Optional custom auth query params used by api_key auth type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_query_params: Option<Vec<AuthQueryParam>>,

    /// Optional request path prefix template used by api_key auth type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_path_prefix: Option<String>,

    /// Optional binding-level signer attached at runtime.
    #[serde(skip)]
    pub signer: Option<AuthSignerConfig>,
}

impl Profile {
    /// Create a new credential with literal secret.
    pub fn new(api_key: String, auth_type: AuthType) -> Self {
        let secret_source = if auth_type == AuthType::OAuth {
            None
        } else {
            Some(SecretSource::Literal {
                value: api_key.clone(),
            })
        };

        Self {
            api_key,
            auth_type,
            description: None,
            oauth: None,
            bootstrap: None,
            bootstrap_state: None,
            name: None,
            secret_source,
            fields: HashMap::new(),
            auth_headers: None,
            auth_query_params: None,
            auth_path_prefix: None,
            signer: None,
        }
    }

    /// Create a new credential with description.
    pub fn with_description(mut self, description: String) -> Self {
        self.description = Some(description);
        self
    }

    pub fn with_oauth(mut self, oauth: OAuthProfile) -> Self {
        self.oauth = Some(oauth);
        self
    }

    pub fn with_secret_env(mut self, key: String) -> Self {
        self.secret_source = Some(SecretSource::Env { key });
        self.api_key.clear();
        self
    }

    pub fn with_secret_op(mut self, reference: String) -> Self {
        self.secret_source = Some(SecretSource::Op { reference });
        self.api_key.clear();
        self
    }

    pub fn set_field_source(&mut self, name: String, source: SecretSource) -> Result<()> {
        let normalized = validate_field_name(&name)?;
        self.fields.insert(normalized, source);
        Ok(())
    }

    pub fn clear_fields(&mut self) {
        self.fields.clear();
    }

    pub fn resolve_field_value(&self, name: &str) -> Result<Option<String>> {
        if let Some(source) = self.fields.get(name) {
            return Ok(Some(source.resolve(self.name.as_deref())?));
        }

        if name == PRIMARY_SECRET_FIELD {
            if self.auth_type == AuthType::OAuth {
                return Ok(self
                    .oauth
                    .as_ref()
                    .and_then(|oauth| oauth.access_token.clone()));
            }

            if let Some(token) = self
                .bootstrap_state
                .as_ref()
                .map(|state| state.access_token.as_str())
                .filter(|value| !value.is_empty())
            {
                return Ok(Some(token.to_string()));
            }

            if let Some(source) = &self.secret_source {
                return Ok(Some(source.resolve(self.name.as_deref())?));
            }

            if !self.api_key.is_empty() {
                return Ok(Some(self.api_key.clone()));
            }
        }

        Ok(None)
    }

    /// Resolve runtime secret from secret_source.
    pub fn resolve_secret(&self) -> Result<Option<String>> {
        self.resolve_field_value(PRIMARY_SECRET_FIELD)
    }

    /// Materialize secret into `api_key` for runtime execution.
    pub fn materialize_runtime(mut self) -> Result<Self> {
        if let Some(secret) = self.resolve_secret()? {
            self.api_key = secret;
        }
        Ok(self)
    }

    /// Describe env-sourced secret references in this profile.
    ///
    /// Entries look like `secret (env DEMO_TOKEN)` for the primary secret and
    /// `field 'password' (env IMAP_PASSWORD)` for named fields. The CLI uses
    /// this to warn when a daemon-resolved credential references environment
    /// the daemon process cannot see.
    pub fn env_sourced_secret_refs(&self) -> Vec<String> {
        let mut refs = Vec::new();
        if let Some(SecretSource::Env { key }) = &self.secret_source {
            refs.push(format!("secret (env {})", key));
        }
        let mut env_fields: Vec<(&String, &String)> = self
            .fields
            .iter()
            .filter_map(|(name, source)| match source {
                SecretSource::Env { key } => Some((name, key)),
                _ => None,
            })
            .collect();
        env_fields.sort_by(|a, b| a.0.cmp(b.0));
        for (name, key) in env_fields {
            refs.push(format!("field '{}' (env {})", name, key));
        }
        refs
    }

    /// Mask the API key for display (show only first 8 and last 4 characters)
    pub fn mask_api_key(&self) -> String {
        let key = self.active_secret_for_masking();
        if key.len() <= 12 {
            return "*".repeat(key.len());
        }
        format!("{}...{}", &key[..8], &key[key.len() - 4..])
    }

    pub fn bearer_token(&self) -> Option<&str> {
        match self.auth_type {
            AuthType::Bearer => self
                .bootstrap_state
                .as_ref()
                .map(|state| state.access_token.as_str())
                .filter(|value| !value.is_empty())
                .or({
                    if self.api_key.is_empty() {
                        None
                    } else {
                        Some(self.api_key.as_str())
                    }
                }),
            AuthType::OAuth => self.oauth.as_ref()?.access_token.as_deref(),
            _ => None,
        }
    }

    pub fn has_bootstrap_config(&self) -> bool {
        self.bootstrap.is_some()
    }

    /// Whether a password-class field is configured for basic-auth transports.
    ///
    /// Basic-auth transports (for example `email-imap-idle`) resolve the
    /// effective secret from the `password`/`app_password` fields, so such a
    /// profile has a usable secret even when the main secret is empty.
    pub fn has_basic_password_field(&self) -> bool {
        BASIC_PASSWORD_FIELD_NAMES
            .iter()
            .any(|name| self.fields.contains_key(*name))
    }

    fn active_secret_for_masking(&self) -> String {
        if let Some(token) = self.bearer_token() {
            return token.to_string();
        }

        if let Some(source) = self.fields.get(PRIMARY_SECRET_FIELD) {
            return match source {
                SecretSource::Literal { value } => value.clone(),
                SecretSource::Env { .. } | SecretSource::Op { .. } => "********".to_string(),
            };
        }

        if !self.api_key.is_empty() {
            return self.api_key.clone();
        }

        if let Some(source) = &self.secret_source {
            return match source {
                SecretSource::Literal { value } => value.clone(),
                SecretSource::Env { .. } | SecretSource::Op { .. } => "********".to_string(),
            };
        }

        String::new()
    }

    pub fn has_custom_api_key_headers(&self) -> bool {
        self.auth_type == AuthType::ApiKey
            && self
                .auth_headers
                .as_ref()
                .is_some_and(|headers| !headers.is_empty())
    }

    pub fn has_custom_api_key_query_params(&self) -> bool {
        self.auth_type == AuthType::ApiKey
            && self
                .auth_query_params
                .as_ref()
                .is_some_and(|params| !params.is_empty())
    }

    pub fn has_custom_api_key_path_prefix(&self) -> bool {
        self.auth_type == AuthType::ApiKey
            && self
                .auth_path_prefix
                .as_ref()
                .is_some_and(|prefix| !prefix.trim().is_empty())
    }

    pub fn api_key_injections_require_secret(&self) -> bool {
        self.auth_type == AuthType::ApiKey
            && (self.auth_headers.as_ref().is_some_and(|headers| {
                !headers.is_empty() && headers.iter().any(AuthHeader::requires_primary_secret)
            }) || self.auth_query_params.as_ref().is_some_and(|params| {
                !params.is_empty() && params.iter().any(AuthQueryParam::requires_primary_secret)
            }) || self
                .auth_path_prefix
                .as_ref()
                .is_some_and(|prefix| !prefix.trim().is_empty() && template_has_secret(prefix)))
    }

    pub fn field_source_kinds(&self) -> Vec<(String, String)> {
        let mut items: Vec<(String, String)> = self
            .fields
            .iter()
            .map(|(name, source)| (name.clone(), source.kind().to_string()))
            .collect();

        if !self.fields.contains_key(PRIMARY_SECRET_FIELD) {
            if let Some(source) = &self.secret_source {
                items.push((PRIMARY_SECRET_FIELD.to_string(), source.kind().to_string()));
            } else if !self.api_key.is_empty() && self.auth_type != AuthType::OAuth {
                items.push((PRIMARY_SECRET_FIELD.to_string(), "literal".to_string()));
            }
        }

        items.sort_by(|a, b| a.0.cmp(&b.0));
        items
    }

    pub fn resolved_api_key_headers(&self) -> Result<Vec<(String, String)>> {
        if self.auth_type != AuthType::ApiKey {
            return Ok(Vec::new());
        }

        if let Some(headers) = &self.auth_headers {
            if !headers.is_empty() {
                let mut values = Vec::with_capacity(headers.len());
                for header in headers {
                    values.push((header.name.clone(), header.render_value(self)?));
                }
                return Ok(values);
            }
        }

        if self.has_custom_api_key_query_params() {
            return Ok(Vec::new());
        }

        if self.signer.is_some() || self.api_key.is_empty() {
            return Ok(Vec::new());
        }

        Ok(vec![("x-api-key".to_string(), self.api_key.clone())])
    }

    pub fn resolved_auth_headers(&self) -> Result<Vec<(String, String)>> {
        let Some(headers) = &self.auth_headers else {
            return Ok(Vec::new());
        };
        let mut values = Vec::with_capacity(headers.len());
        for header in headers {
            values.push((header.name.clone(), header.render_value(self)?));
        }
        Ok(values)
    }

    pub fn resolved_api_key_query_params(&self) -> Result<Vec<(String, String)>> {
        if self.auth_type != AuthType::ApiKey {
            return Ok(Vec::new());
        }

        if let Some(params) = &self.auth_query_params {
            if !params.is_empty() {
                let mut values = Vec::with_capacity(params.len());
                for param in params {
                    values.push((param.name.clone(), param.render_value(self)?));
                }
                return Ok(values);
            }
        }

        Ok(Vec::new())
    }

    pub fn resolved_auth_query_params(&self) -> Result<Vec<(String, String)>> {
        let Some(params) = &self.auth_query_params else {
            return Ok(Vec::new());
        };
        let mut values = Vec::with_capacity(params.len());
        for param in params {
            values.push((param.name.clone(), param.render_value(self)?));
        }
        Ok(values)
    }

    pub fn resolved_api_key_path_prefix(&self) -> Result<Option<String>> {
        if self.auth_type != AuthType::ApiKey {
            return Ok(None);
        }

        let Some(prefix) = &self.auth_path_prefix else {
            return Ok(None);
        };
        if prefix.trim().is_empty() {
            return Ok(None);
        }

        let rendered = render_template(prefix, self, "auth path prefix")?;
        Ok(Some(normalize_auth_path_prefix(&rendered)?))
    }
}

pub fn validate_signer_config(config: &AuthSignerConfig) -> Result<()> {
    match config {
        AuthSignerConfig::HmacQueryV1(hmac) => {
            if hmac.algorithm != SignerAlgorithm::HmacSha256 {
                anyhow::bail!("hmac_query_v1 signer requires algorithm=hmac_sha256");
            }
            validate_field_name(&hmac.signing_field)?;
            validate_query_param_name(&hmac.signature_param)?;
            if let Some(timestamp_param) = &hmac.timestamp_param {
                validate_query_param_name(timestamp_param)?;
            }

            match (&hmac.key_field, &hmac.key_placement, &hmac.key_name) {
                (None, None, None) => {}
                (Some(field), Some(_), Some(name)) => {
                    validate_field_name(field)?;
                    match hmac.key_placement {
                        Some(SignerValuePlacement::Query) => {
                            validate_query_param_name(name)?;
                        }
                        Some(SignerValuePlacement::Header) => {
                            validate_header_name(name)?;
                        }
                        None => unreachable!(),
                    };
                }
                _ => {
                    anyhow::bail!(
                        "hmac_query_v1 signer requires key_field, key_placement, and key_name to be set together"
                    );
                }
            }
        }
        AuthSignerConfig::Ed25519QueryV1(ed25519) => {
            if ed25519.algorithm != SignerAlgorithm::Ed25519 {
                anyhow::bail!("ed25519_query_v1 signer requires algorithm=ed25519");
            }
            validate_field_name(&ed25519.signing_field)?;
            validate_query_param_name(&ed25519.signature_param)?;
            if let Some(timestamp_param) = &ed25519.timestamp_param {
                validate_query_param_name(timestamp_param)?;
            }

            match (
                &ed25519.key_field,
                &ed25519.key_placement,
                &ed25519.key_name,
            ) {
                (None, None, None) => {}
                (Some(field), Some(_), Some(name)) => {
                    validate_field_name(field)?;
                    match ed25519.key_placement {
                        Some(SignerValuePlacement::Query) => {
                            validate_query_param_name(name)?;
                        }
                        Some(SignerValuePlacement::Header) => {
                            validate_header_name(name)?;
                        }
                        None => unreachable!(),
                    };
                }
                _ => {
                    anyhow::bail!(
                        "ed25519_query_v1 signer requires key_field, key_placement, and key_name to be set together"
                    );
                }
            }

            if ed25519.signature_encoding != SignatureEncoding::Base64 {
                anyhow::bail!("ed25519_query_v1 signer requires signature_encoding=base64");
            }
        }
        AuthSignerConfig::JwtBearerV1(jwt) => {
            if jwt.algorithm != JwtSignerAlgorithm::Es256 {
                anyhow::bail!("jwt_bearer_v1 signer requires algorithm=es256");
            }
            validate_field_name(&jwt.private_key_field)?;
            if jwt.expires_in_seconds == 0 {
                anyhow::bail!("jwt_bearer_v1 signer requires expires_in_seconds > 0");
            }
            if jwt
                .header_typ
                .as_deref()
                .is_some_and(|value| value.trim().is_empty())
            {
                anyhow::bail!("jwt_bearer_v1 signer header_typ cannot be empty");
            }
            if let Some(field) = jwt.header_kid_field.as_deref() {
                validate_field_name(field)?;
            }

            let mut claim_names = HashSet::new();
            for name in jwt.claims.static_claims.keys() {
                validate_jwt_claim_name(name)?;
                claim_names.insert(name.as_str());
            }
            for (name, field_name) in &jwt.claims.from_fields {
                validate_jwt_claim_name(name)?;
                validate_field_name(field_name)?;
                if !claim_names.insert(name.as_str()) {
                    anyhow::bail!(
                        "jwt_bearer_v1 signer defines claim '{}' more than once",
                        name
                    );
                }
            }
            for name in jwt.claims.time.keys() {
                validate_jwt_claim_name(name)?;
                if !claim_names.insert(name.as_str()) {
                    anyhow::bail!(
                        "jwt_bearer_v1 signer defines claim '{}' more than once",
                        name
                    );
                }
            }
            if let Some(request_claim) = &jwt.request_claim {
                validate_jwt_claim_name(&request_claim.name)?;
                if !claim_names.insert(request_claim.name.as_str()) {
                    anyhow::bail!(
                        "jwt_bearer_v1 signer defines claim '{}' more than once",
                        request_claim.name
                    );
                }
                if request_claim.value_template.trim().is_empty() {
                    anyhow::bail!(
                        "jwt_bearer_v1 signer request_claim value_template cannot be empty"
                    );
                }
                parse_request_template_tokens(&request_claim.value_template)?;
            }
        }
    }

    Ok(())
}

pub fn validate_auth_headers(headers: &[AuthHeader]) -> Result<()> {
    if headers.is_empty() {
        anyhow::bail!("Custom auth headers cannot be empty");
    }

    let mut seen = HashSet::new();
    for header in headers {
        validate_header_name(&header.name)?;
        validate_header_template(&header.template)?;
        let key = header.name.to_ascii_lowercase();
        if !seen.insert(key) {
            anyhow::bail!("Duplicate auth header '{}'", header.name);
        }
    }
    Ok(())
}

pub fn validate_auth_query_params(params: &[AuthQueryParam]) -> Result<()> {
    if params.is_empty() {
        anyhow::bail!("Custom auth query params cannot be empty");
    }

    let mut seen = HashSet::new();
    for param in params {
        validate_query_param_name(&param.name)?;
        validate_template(&param.template)?;
        if !seen.insert(param.name.clone()) {
            anyhow::bail!("Duplicate auth query param '{}'", param.name);
        }
    }
    Ok(())
}

pub fn validate_auth_path_prefix_template(template: &str) -> Result<String> {
    validate_template(template)?;
    normalize_auth_path_prefix(template)
}

pub fn validate_header_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Header name cannot be empty");
    }

    reqwest::header::HeaderName::from_bytes(trimmed.as_bytes())
        .map_err(|_| anyhow::anyhow!("Invalid header name '{}'", trimmed))?;
    Ok(trimmed.to_string())
}

pub fn validate_template(template: &str) -> Result<()> {
    parse_template_tokens(template).map(|_| ())
}

pub fn validate_header_template(template: &str) -> Result<()> {
    validate_template(template)
}

pub fn validate_query_param_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Query param name cannot be empty");
    }
    if trimmed.contains('=') {
        anyhow::bail!("Invalid query param name '{}'", trimmed);
    }
    Ok(trimmed.to_string())
}

pub fn validate_jwt_claim_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        anyhow::bail!("JWT claim name cannot be empty");
    }
    if trimmed.chars().any(char::is_whitespace) {
        anyhow::bail!("JWT claim name '{}' cannot contain whitespace", trimmed);
    }
    Ok(trimmed.to_string())
}

pub fn normalize_auth_path_prefix(prefix: &str) -> Result<String> {
    let trimmed = prefix.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Auth path prefix template cannot be empty");
    }

    let with_leading = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{}", trimmed)
    };

    let normalized = if with_leading.len() > 1 {
        with_leading.trim_end_matches('/').to_string()
    } else {
        with_leading
    };

    if normalized == "/" {
        anyhow::bail!("Auth path prefix template cannot be '/'");
    }

    Ok(normalized)
}

pub fn validate_field_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Field name cannot be empty");
    }
    if !trimmed
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        anyhow::bail!(
            "Invalid field name '{}'. Allowed: letters, digits, '_', '-'",
            trimmed
        );
    }
    Ok(trimmed.to_string())
}

pub fn parse_field_source(spec: &str) -> Result<SecretSource> {
    if let Some(value) = spec.strip_prefix("literal:") {
        return Ok(SecretSource::Literal {
            value: value.to_string(),
        });
    }
    if let Some(key) = spec.strip_prefix("env:") {
        let key = key.trim();
        if key.is_empty() {
            anyhow::bail!("Invalid field source '{}': env name cannot be empty", spec);
        }
        return Ok(SecretSource::Env {
            key: key.to_string(),
        });
    }
    if spec.starts_with("op://") {
        return Ok(SecretSource::Op {
            reference: spec.to_string(),
        });
    }

    anyhow::bail!(
        "Invalid field source '{}'. Use literal:<value>, env:<VAR>, or op://...",
        spec
    )
}

pub fn parse_field_spec(spec: &str) -> Result<(String, SecretSource)> {
    let Some((name, source)) = spec.split_once('=') else {
        anyhow::bail!(
            "Invalid --field '{}'. Expected format: <field-name>=<source>",
            spec
        );
    };
    Ok((
        validate_field_name(name)?,
        parse_field_source(source.trim())?,
    ))
}

pub fn validate_json_pointer(pointer: &str, label: &str) -> Result<()> {
    if pointer.is_empty() || !pointer.starts_with('/') {
        anyhow::bail!(
            "{} must be a JSON pointer starting with '/': {}",
            label,
            pointer
        );
    }
    Ok(())
}

pub fn validate_token_bootstrap_config(config: &TokenBootstrapConfig) -> Result<()> {
    url::Url::parse(&config.token_endpoint).with_context(|| {
        format!(
            "Invalid token bootstrap endpoint '{}': expected a valid URL",
            config.token_endpoint
        )
    })?;
    validate_template(&config.request_json)?;
    if !config.headers.is_empty() {
        validate_auth_headers(&config.headers)?;
    }
    validate_json_pointer(&config.access_token_pointer, "access token pointer")?;
    validate_json_pointer(&config.expires_in_pointer, "expires_in pointer")?;
    if let Some(pointer) = &config.token_type_pointer {
        validate_json_pointer(pointer, "token type pointer")?;
    }
    match (&config.success_code_pointer, &config.success_code_value) {
        (Some(pointer), Some(value)) => {
            validate_json_pointer(pointer, "success code pointer")?;
            serde_json::from_str::<JsonValue>(value).with_context(|| {
                format!(
                    "Invalid success-code value '{}': expected a valid JSON literal",
                    value
                )
            })?;
        }
        (None, None) => {}
        _ => {
            anyhow::bail!("success-code-pointer and success-code-value must be provided together");
        }
    }
    Ok(())
}

pub fn template_has_secret(template: &str) -> bool {
    match parse_template_tokens(template) {
        Ok(tokens) => tokens
            .iter()
            .any(|token| matches!(token, TemplateToken::Secret)),
        Err(_) => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateToken {
    Secret,
    Field(String),
    Env(String),
    Op(String),
    RequestMethod,
    RequestHost,
    RequestPath,
}

pub fn parse_template_tokens(template: &str) -> Result<Vec<TemplateToken>> {
    parse_template_tokens_with_request(template, false)
}

pub fn parse_request_template_tokens(template: &str) -> Result<Vec<TemplateToken>> {
    parse_template_tokens_with_request(template, true)
}

pub fn parse_template_tokens_with_request(
    template: &str,
    allow_request_tokens: bool,
) -> Result<Vec<TemplateToken>> {
    let mut tokens = Vec::new();
    let mut cursor = 0usize;
    while let Some(start_rel) = template[cursor..].find("{{") {
        let start = cursor + start_rel;
        let rest = &template[start + 2..];
        let Some(end_rel) = rest.find("}}") else {
            anyhow::bail!("Unclosed template token in '{}'", template);
        };
        let end = start + 2 + end_rel;
        let raw = template[start + 2..end].trim();

        let token = if raw == "secret" {
            TemplateToken::Secret
        } else if let Some(field_name) = raw.strip_prefix("field:") {
            TemplateToken::Field(validate_field_name(field_name.trim())?)
        } else if allow_request_tokens && raw == "request.method" {
            TemplateToken::RequestMethod
        } else if allow_request_tokens && raw == "request.host" {
            TemplateToken::RequestHost
        } else if allow_request_tokens && raw == "request.path" {
            TemplateToken::RequestPath
        } else if let Some(env_key) = raw.strip_prefix("env:") {
            let env_key = env_key.trim();
            if env_key.is_empty() {
                anyhow::bail!("Invalid template token '{{{{{}}}}}'", raw);
            }
            TemplateToken::Env(env_key.to_string())
        } else if raw.starts_with("op://") {
            TemplateToken::Op(raw.to_string())
        } else {
            anyhow::bail!("Unsupported template token '{{{{{}}}}}'", raw);
        };
        tokens.push(token);
        cursor = end + 2;
    }
    if template[cursor..].contains("}}") {
        anyhow::bail!("Unexpected closing template token in '{}'", template);
    }
    Ok(tokens)
}

pub fn render_template(template: &str, profile: &Profile, target: &str) -> Result<String> {
    render_template_with_context(template, profile, None, target)
}

pub fn render_request_template(
    template: &str,
    profile: &Profile,
    request_context: &AuthRequestContext,
    target: &str,
) -> Result<String> {
    render_template_with_context(template, profile, Some(request_context), target)
}

pub fn render_template_with_context(
    template: &str,
    profile: &Profile,
    request_context: Option<&AuthRequestContext>,
    target: &str,
) -> Result<String> {
    let _ = parse_template_tokens_with_request(template, request_context.is_some())?;

    let resolved_request = request_context
        .map(ResolvedRequestTemplateContext::from_request_context)
        .transpose()?;
    let mut rendered = String::new();
    let mut cursor = 0usize;
    while let Some(start_rel) = template[cursor..].find("{{") {
        let start = cursor + start_rel;
        rendered.push_str(&template[cursor..start]);
        let rest = &template[start + 2..];
        let end_rel = rest
            .find("}}")
            .ok_or_else(|| anyhow::anyhow!("Unclosed template token in '{}'", template))?;
        let end = start + 2 + end_rel;
        let raw = template[start + 2..end].trim();

        if raw == "secret" {
            let Some(value) = profile.resolve_secret()? else {
                anyhow::bail!(
                    "Credential '{}' requires a secret for '{{{{secret}}}}' {} template",
                    profile.name.as_deref().unwrap_or("unknown"),
                    target
                );
            };
            if value.is_empty() {
                anyhow::bail!(
                    "Credential '{}' requires a non-empty secret for '{{{{secret}}}}' {} template",
                    profile.name.as_deref().unwrap_or("unknown"),
                    target
                );
            }
            rendered.push_str(&value);
        } else if let Some(field_name) = raw.strip_prefix("field:") {
            let field_name = validate_field_name(field_name.trim())?;
            debug_assert!(validate_field_name(&field_name).is_ok());
            let Some(value) = profile.resolve_field_value(&field_name)? else {
                anyhow::bail!(
                    "Credential '{}' is missing field '{}' required by {} template",
                    profile.name.as_deref().unwrap_or("unknown"),
                    field_name,
                    target
                );
            };
            rendered.push_str(&value);
        } else if let Some(env_key) = raw.strip_prefix("env:") {
            let env_key = env_key.trim();
            let value = std::env::var(env_key).map_err(|_| {
                anyhow::anyhow!(
                    "Credential '{}' expects env var '{}' for {} template but it is not set",
                    profile.name.as_deref().unwrap_or("unknown"),
                    env_key,
                    target
                )
            })?;
            rendered.push_str(&value);
        } else if raw.starts_with("op://") {
            let value = resolve_op_secret(raw, profile.name.as_deref())?;
            rendered.push_str(&value);
        } else if raw == "request.method" {
            let Some(request) = resolved_request.as_ref() else {
                anyhow::bail!("Unsupported template token '{{{{{}}}}}'", raw);
            };
            rendered.push_str(&request.method);
        } else if raw == "request.host" {
            let Some(request) = resolved_request.as_ref() else {
                anyhow::bail!("Unsupported template token '{{{{{}}}}}'", raw);
            };
            rendered.push_str(&request.host);
        } else if raw == "request.path" {
            let Some(request) = resolved_request.as_ref() else {
                anyhow::bail!("Unsupported template token '{{{{{}}}}}'", raw);
            };
            rendered.push_str(&request.path);
        } else {
            anyhow::bail!("Unsupported template token '{{{{{}}}}}'", raw);
        }

        cursor = end + 2;
    }
    rendered.push_str(&template[cursor..]);
    Ok(rendered)
}

pub struct ResolvedRequestTemplateContext {
    method: String,
    host: String,
    path: String,
}

impl ResolvedRequestTemplateContext {
    fn from_request_context(context: &AuthRequestContext) -> Result<Self> {
        let parsed = url::Url::parse(&context.url).with_context(|| {
            format!("Invalid endpoint URL for request template: {}", context.url)
        })?;
        let host = parsed
            .host_str()
            .ok_or_else(|| anyhow::anyhow!("Request URL '{}' is missing host", context.url))?;
        let host = match parsed.port() {
            Some(port) => format!("{}:{}", host, port),
            None => host.to_string(),
        };
        Ok(Self {
            method: context.method.to_ascii_uppercase(),
            host,
            path: parsed.path().to_string(),
        })
    }
}

pub fn resolve_op_secret(reference: &str, credential_name: Option<&str>) -> Result<String> {
    let output = match std::process::Command::new("op")
        .arg("read")
        .arg(reference)
        .arg("--no-newline")
        .output()
    {
        Ok(output) => output,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            anyhow::bail!(
                "Credential '{}' uses 1Password secret source, but 'op' CLI was not found in PATH. Install it from https://developer.1password.com/docs/cli/",
                credential_name.unwrap_or("unknown")
            );
        }
        Err(err) => {
            anyhow::bail!(
                "Failed to execute 'op read' for credential '{}': {}",
                credential_name.unwrap_or("unknown"),
                err
            );
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = sanitize_command_error(&stderr);
        anyhow::bail!(
            "Failed to resolve 1Password secret for credential '{}': {}",
            credential_name.unwrap_or("unknown"),
            message
        );
    }

    let value = String::from_utf8(output.stdout)
        .context("Failed to decode 1Password CLI output as UTF-8")?
        .trim_end_matches(['\r', '\n'])
        .to_string();
    if value.is_empty() {
        anyhow::bail!(
            "1Password secret reference returned empty value for credential '{}'",
            credential_name.unwrap_or("unknown")
        );
    }
    Ok(value)
}

pub fn sanitize_command_error(stderr: &str) -> String {
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        return "unknown error".to_string();
    }

    let single_line = trimmed.lines().next().unwrap_or(trimmed).trim();
    let mut truncated = String::new();
    let mut char_count = 0usize;
    for ch in single_line.chars() {
        if char_count >= 240 {
            break;
        }
        truncated.push(ch);
        char_count += 1;
    }
    if single_line.chars().count() > char_count {
        truncated.push_str("...");
    }
    truncated
}

pub fn upsert_query_pair(pairs: &mut Vec<(String, String)>, name: &str, value: String) {
    pairs.retain(|(key, _)| key != name);
    pairs.push((name.to_string(), value));
}

pub fn encode_query_pairs(pairs: &[(String, String)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (name, value) in pairs {
        serializer.append_pair(name, value);
    }
    serializer.finish()
}

pub fn canonicalize_pairs(
    pairs: &[(String, String)],
    mode: &QueryCanonicalizationMode,
) -> Vec<(String, String)> {
    let mut canonical = pairs.to_vec();
    if matches!(mode, QueryCanonicalizationMode::SortByKey) {
        canonical.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    }
    canonical
}

pub fn current_timestamp(unit: &TimestampUnit) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    match unit {
        TimestampUnit::Seconds => now.as_secs().to_string(),
        TimestampUnit::Milliseconds => now.as_millis().to_string(),
    }
}

pub fn hmac_sha256(secret: &str, data: &[u8]) -> Vec<u8> {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    type HmacSha256 = Hmac<Sha256>;

    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .expect("HMAC-SHA256 accepts arbitrary key sizes");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

pub fn ed25519_sign(private_key_pem: &str, data: &[u8]) -> Result<Vec<u8>> {
    use ed25519_dalek::pkcs8::DecodePrivateKey;
    use ed25519_dalek::Signer;

    let signing_key =
        ed25519_dalek::SigningKey::from_pkcs8_pem(private_key_pem.trim()).map_err(|err| {
            anyhow::anyhow!("Failed to parse Ed25519 private key as PKCS#8 PEM: {}", err)
        })?;
    Ok(signing_key.sign(data).to_bytes().to_vec())
}

pub fn encode_signature(bytes: &[u8], encoding: &SignatureEncoding) -> String {
    match encoding {
        SignatureEncoding::Hex => bytes.iter().map(|byte| format!("{:02x}", byte)).collect(),
        SignatureEncoding::Base64 => {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(bytes)
        }
    }
}

pub fn upsert_header(headers: &mut Vec<(String, String)>, name: &str, value: String) {
    headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
    headers.push((name.to_string(), value));
}

pub fn unix_timestamp_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn encoding_key_from_es256_private_key_pem(
    private_key_pem: &str,
) -> Result<jsonwebtoken::EncodingKey> {
    use jsonwebtoken::EncodingKey;
    use p256::pkcs8::EncodePrivateKey;

    let trimmed = private_key_pem.trim();
    if let Ok(key) = EncodingKey::from_ec_pem(trimmed.as_bytes()) {
        return Ok(key);
    }

    let secret_key = p256::SecretKey::from_sec1_pem(trimmed).map_err(|err| {
        anyhow::anyhow!(
            "Failed to parse ES256 private key as PEM for jwt_bearer_v1 signer: {}",
            err
        )
    })?;
    let pkcs8_pem = secret_key
        .to_pkcs8_pem(p256::pkcs8::LineEnding::LF)
        .map_err(|err| {
            anyhow::anyhow!(
            "Failed to normalize SEC1 ES256 private key to PKCS#8 PEM for jwt_bearer_v1 signer: {}",
            err
        )
        })?;
    EncodingKey::from_ec_pem(pkcs8_pem.as_bytes()).map_err(|err| {
        anyhow::anyhow!(
            "Failed to parse normalized PKCS#8 ES256 private key as PEM for jwt_bearer_v1 signer: {}",
            err
        )
    })
}

pub fn sign_jwt_bearer_token(
    config: &JwtBearerSignerConfig,
    request_context: &AuthRequestContext,
    profile: &Profile,
) -> Result<String> {
    use jsonwebtoken::{Algorithm, Header};

    let Some(private_key) = profile.resolve_field_value(&config.private_key_field)? else {
        anyhow::bail!(
            "Credential '{}' is missing field '{}' required by jwt_bearer_v1 signer",
            profile.name.as_deref().unwrap_or("unknown"),
            config.private_key_field
        );
    };
    let encoding_key = encoding_key_from_es256_private_key_pem(&private_key)?;

    let mut header = Header::new(Algorithm::ES256);
    header.typ = Some(
        config
            .header_typ
            .clone()
            .unwrap_or_else(|| "JWT".to_string()),
    );
    if let Some(field_name) = config.header_kid_field.as_deref() {
        let Some(value) = profile.resolve_field_value(field_name)? else {
            anyhow::bail!(
                "Credential '{}' is missing field '{}' required by jwt_bearer_v1 signer",
                profile.name.as_deref().unwrap_or("unknown"),
                field_name
            );
        };
        header.kid = Some(value);
    }

    let now = unix_timestamp_seconds();
    let mut claims = JsonMap::new();
    for (name, value) in &config.claims.static_claims {
        claims.insert(name.clone(), JsonValue::String(value.clone()));
    }
    for (name, field_name) in &config.claims.from_fields {
        let Some(value) = profile.resolve_field_value(field_name)? else {
            anyhow::bail!(
                "Credential '{}' is missing field '{}' required by jwt_bearer_v1 signer",
                profile.name.as_deref().unwrap_or("unknown"),
                field_name
            );
        };
        claims.insert(name.clone(), JsonValue::String(value));
    }
    for (name, value) in &config.claims.time {
        let claim_value = match value {
            JwtTimeClaimValue::Now => now,
            JwtTimeClaimValue::NowPlusTtl => now + config.expires_in_seconds,
        };
        claims.insert(
            name.clone(),
            JsonValue::Number(serde_json::Number::from(claim_value)),
        );
    }
    if let Some(request_claim) = &config.request_claim {
        let value = render_request_template(
            &request_claim.value_template,
            profile,
            request_context,
            "jwt_bearer_v1 request claim",
        )?;
        let value = match request_claim.format {
            JwtRequestClaimFormat::String => JsonValue::String(value),
            JwtRequestClaimFormat::SingleElementArray => {
                JsonValue::Array(vec![JsonValue::String(value)])
            }
        };
        claims.insert(request_claim.name.clone(), value);
    }

    jsonwebtoken::encode(&header, &JsonValue::Object(claims), &encoding_key)
        .context("Failed to encode JWT for jwt_bearer_v1 signer")
}

pub fn signer_key_header(
    key_field: Option<&String>,
    key_placement: Option<&SignerValuePlacement>,
    key_name: Option<&String>,
    profile: &Profile,
) -> Result<Option<(String, String)>> {
    let (Some(field_name), Some(SignerValuePlacement::Header), Some(header_name)) =
        (key_field, key_placement, key_name)
    else {
        return Ok(None);
    };

    let Some(value) = profile.resolve_field_value(field_name)? else {
        anyhow::bail!(
            "Credential '{}' is missing field '{}' required by signer header injection",
            profile.name.as_deref().unwrap_or("unknown"),
            field_name
        );
    };
    Ok(Some((header_name.clone(), value)))
}

pub fn signer_header(
    request_context: Option<&AuthRequestContext>,
    profile: &Profile,
) -> Result<Option<(String, String)>> {
    match profile.signer.as_ref() {
        Some(AuthSignerConfig::HmacQueryV1(config)) => signer_key_header(
            config.key_field.as_ref(),
            config.key_placement.as_ref(),
            config.key_name.as_ref(),
            profile,
        ),
        Some(AuthSignerConfig::Ed25519QueryV1(config)) => signer_key_header(
            config.key_field.as_ref(),
            config.key_placement.as_ref(),
            config.key_name.as_ref(),
            profile,
        ),
        Some(AuthSignerConfig::JwtBearerV1(config)) => {
            let request_context = request_context.ok_or_else(|| {
                anyhow::anyhow!("jwt_bearer_v1 signer requires request method and URL context")
            })?;
            Ok(Some((
                "authorization".to_string(),
                format!(
                    "Bearer {}",
                    sign_jwt_bearer_token(config, request_context, profile)?
                ),
            )))
        }
        None => Ok(None),
    }
}

pub fn apply_signer_to_url(
    request_context: &AuthRequestContext,
    profile: &Profile,
) -> Result<String> {
    let Some(config) = profile.signer.as_ref() else {
        return Ok(request_context.url.clone());
    };

    if matches!(config, AuthSignerConfig::JwtBearerV1(_)) {
        return Ok(request_context.url.clone());
    }

    let mut parsed = url::Url::parse(&request_context.url)
        .with_context(|| format!("Invalid endpoint URL for signer: {}", request_context.url))?;
    let mut pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();

    let (
        signature_param,
        timestamp_param,
        timestamp_unit,
        key_field,
        key_placement,
        key_name,
        signing_field,
        signature_encoding,
        canonicalization_mode,
    ) = match config {
        AuthSignerConfig::HmacQueryV1(config) => (
            &config.signature_param,
            config.timestamp_param.as_ref(),
            config
                .timestamp_unit
                .as_ref()
                .unwrap_or(&TimestampUnit::Milliseconds),
            config.key_field.as_ref(),
            config.key_placement.as_ref(),
            config.key_name.as_ref(),
            &config.signing_field,
            &config.signature_encoding,
            &config.canonicalization.mode,
        ),
        AuthSignerConfig::Ed25519QueryV1(config) => (
            &config.signature_param,
            config.timestamp_param.as_ref(),
            config
                .timestamp_unit
                .as_ref()
                .unwrap_or(&TimestampUnit::Milliseconds),
            config.key_field.as_ref(),
            config.key_placement.as_ref(),
            config.key_name.as_ref(),
            &config.signing_field,
            &config.signature_encoding,
            &config.canonicalization.mode,
        ),
        AuthSignerConfig::JwtBearerV1(_) => unreachable!("jwt_bearer_v1 does not modify URL"),
    };

    pairs.retain(|(name, _)| name != signature_param);

    if let Some(timestamp_param) = timestamp_param {
        upsert_query_pair(
            &mut pairs,
            timestamp_param,
            current_timestamp(timestamp_unit),
        );
    }

    if let (Some(field_name), Some(SignerValuePlacement::Query), Some(param_name)) =
        (key_field, key_placement, key_name)
    {
        let Some(value) = profile.resolve_field_value(field_name)? else {
            anyhow::bail!(
                "Credential '{}' is missing field '{}' required by signer query injection",
                profile.name.as_deref().unwrap_or("unknown"),
                field_name
            );
        };
        upsert_query_pair(&mut pairs, param_name, value);
    }

    let canonical_pairs = canonicalize_pairs(&pairs, canonicalization_mode);
    let canonical_query = encode_query_pairs(&canonical_pairs);
    let Some(signing_secret) = profile.resolve_field_value(signing_field)? else {
        anyhow::bail!(
            "Credential '{}' is missing signing field '{}'",
            profile.name.as_deref().unwrap_or("unknown"),
            signing_field
        );
    };
    let signature_bytes = match config {
        AuthSignerConfig::HmacQueryV1(_) => {
            hmac_sha256(&signing_secret, canonical_query.as_bytes())
        }
        AuthSignerConfig::Ed25519QueryV1(_) => {
            ed25519_sign(&signing_secret, canonical_query.as_bytes())?
        }
        AuthSignerConfig::JwtBearerV1(_) => unreachable!("jwt_bearer_v1 does not sign URL"),
    };
    let signature = encode_signature(&signature_bytes, signature_encoding);

    pairs.push((signature_param.clone(), signature));
    let final_pairs = canonicalize_pairs(&pairs, canonicalization_mode);
    let final_query = encode_query_pairs(&final_pairs);
    parsed.set_query(Some(&final_query));
    Ok(parsed.to_string())
}

/// Apply authentication to a reqwest request builder.
pub fn apply_auth_to_request(
    request_builder: reqwest::RequestBuilder,
    auth_type: &AuthType,
    api_key: &str,
) -> reqwest::RequestBuilder {
    match auth_type {
        AuthType::Bearer => request_builder.bearer_auth(api_key),
        AuthType::ApiKey => request_builder.header("X-API-Key", api_key),
        AuthType::Basic => {
            let parts: Vec<&str> = api_key.splitn(2, ':').collect();
            if parts.len() == 2 {
                request_builder.basic_auth(parts[0], Some(parts[1]))
            } else {
                request_builder.basic_auth(api_key, Option::<&str>::None)
            }
        }
        AuthType::OAuth => request_builder.bearer_auth(api_key),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRequestAuth {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

impl ResolvedRequestAuth {
    /// Whether this snapshot contains valid, non-empty HTTP auth headers
    /// different from the ones used for the rejected request.
    #[doc(hidden)]
    pub fn has_replacement_headers(&self, rejected: &Self) -> bool {
        use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

        fn header_map(auth: &ResolvedRequestAuth) -> Option<HeaderMap> {
            let mut headers = HeaderMap::new();
            for (name, value) in &auth.headers {
                headers.append(
                    HeaderName::from_bytes(name.as_bytes()).ok()?,
                    HeaderValue::from_str(value).ok()?,
                );
            }
            Some(headers)
        }

        match (header_map(self), header_map(rejected)) {
            (Some(new), Some(old)) => !new.is_empty() && new != old,
            _ => false,
        }
    }
}

#[allow(dead_code)]
pub fn resolved_profile_auth_headers(profile: &Profile) -> Result<Vec<(String, String)>> {
    let mut headers = match profile.auth_type {
        AuthType::Bearer | AuthType::OAuth => {
            vec![(
                "authorization".to_string(),
                format!("Bearer {}", profile.api_key),
            )]
        }
        AuthType::ApiKey => profile.resolved_api_key_headers()?,
        AuthType::Basic => {
            use base64::Engine;

            let parts: Vec<&str> = profile.api_key.splitn(2, ':').collect();
            let basic_cred = if parts.len() == 2 {
                format!("{}:{}", parts[0], parts[1])
            } else {
                format!("{}:", parts[0])
            };
            let encoded = base64::engine::general_purpose::STANDARD.encode(basic_cred);
            vec![("authorization".to_string(), format!("Basic {}", encoded))]
        }
    };

    if let Some((name, value)) = signer_header(None, profile)? {
        headers.push((name, value));
    }

    Ok(headers)
}

pub fn resolved_profile_auth_headers_for_request(
    request_context: &AuthRequestContext,
    profile: &Profile,
) -> Result<Vec<(String, String)>> {
    let mut headers = match profile.auth_type {
        AuthType::Bearer | AuthType::OAuth
            if profile
                .auth_headers
                .as_ref()
                .is_none_or(|headers| headers.is_empty())
                && profile
                    .auth_query_params
                    .as_ref()
                    .is_none_or(|params| params.is_empty()) =>
        {
            vec![(
                "authorization".to_string(),
                format!("Bearer {}", profile.api_key),
            )]
        }
        AuthType::Bearer | AuthType::OAuth => profile.resolved_auth_headers()?,
        AuthType::ApiKey => profile.resolved_api_key_headers()?,
        AuthType::Basic => {
            use base64::Engine;

            let parts: Vec<&str> = profile.api_key.splitn(2, ':').collect();
            let basic_cred = if parts.len() == 2 {
                format!("{}:{}", parts[0], parts[1])
            } else {
                format!("{}:", parts[0])
            };
            let encoded = base64::engine::general_purpose::STANDARD.encode(basic_cred);
            vec![("authorization".to_string(), format!("Basic {}", encoded))]
        }
    };

    if let Some((name, value)) = signer_header(Some(request_context), profile)? {
        upsert_header(&mut headers, &name, value);
    }

    Ok(headers)
}

pub fn resolve_profile_request_auth(url: &str, profile: &Profile) -> Result<ResolvedRequestAuth> {
    resolve_profile_operation_request_auth(&AuthRequestContext::new("GET", url), profile)
}

pub fn resolve_profile_request_auth_with_context(
    request_context: &AuthRequestContext,
    profile: &Profile,
) -> Result<ResolvedRequestAuth> {
    Ok(ResolvedRequestAuth {
        url: apply_profile_auth_to_url_internal(
            &request_context.url,
            profile,
            Some(request_context),
        )?,
        headers: resolved_profile_auth_headers_for_request(request_context, profile)?,
    })
}

pub fn resolve_profile_operation_request_auth(
    request_context: &AuthRequestContext,
    profile: &Profile,
) -> Result<ResolvedRequestAuth> {
    let url = apply_profile_auth_path_prefix(&request_context.url, profile)?;
    let request_context = AuthRequestContext::new(&request_context.method, &url);
    Ok(ResolvedRequestAuth {
        url: apply_profile_auth_to_url_internal(
            &request_context.url,
            profile,
            Some(&request_context),
        )?,
        headers: resolved_profile_auth_headers_for_request(&request_context, profile)?,
    })
}

/// Apply authentication from a credential profile to a reqwest request builder.
#[allow(dead_code)]
pub fn apply_profile_auth_to_request(
    mut request_builder: reqwest::RequestBuilder,
    profile: &Profile,
) -> Result<reqwest::RequestBuilder> {
    if matches!(profile.signer, Some(AuthSignerConfig::JwtBearerV1(_))) {
        anyhow::bail!("jwt_bearer_v1 signer requires request method and URL context");
    }
    for (name, value) in resolved_profile_auth_headers(profile)? {
        request_builder = request_builder.header(name, value);
    }

    Ok(request_builder)
}

#[allow(dead_code)]
pub fn apply_profile_auth_to_operation_url(url: &str, profile: &Profile) -> Result<String> {
    let url = apply_profile_auth_path_prefix(url, profile)?;
    apply_profile_auth_to_url_internal(&url, profile, Some(&AuthRequestContext::new("GET", &url)))
}

#[allow(dead_code)]
pub fn apply_profile_auth_to_url(url: &str, profile: &Profile) -> Result<String> {
    apply_profile_auth_to_url_internal(url, profile, Some(&AuthRequestContext::new("GET", url)))
}

pub fn apply_profile_auth_to_url_internal(
    url: &str,
    profile: &Profile,
    request_context: Option<&AuthRequestContext>,
) -> Result<String> {
    let mut authed_url = url.to_string();
    if (profile.auth_type == AuthType::ApiKey || profile.auth_type == AuthType::OAuth)
        && profile
            .auth_query_params
            .as_ref()
            .is_some_and(|params| !params.is_empty())
    {
        let mut parsed = url::Url::parse(&authed_url)
            .with_context(|| format!("Invalid endpoint URL for auth query params: {}", url))?;
        let rendered = profile.resolved_auth_query_params()?;
        if !rendered.is_empty() {
            let mut pairs: Vec<(String, String)> = parsed
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            pairs.retain(|(key, _)| !rendered.iter().any(|(name, _)| name == key));
            pairs.extend(rendered);

            parsed.query_pairs_mut().clear().extend_pairs(pairs);
            authed_url = parsed.to_string();
        }
    }

    let request_context = request_context
        .cloned()
        .unwrap_or_else(|| AuthRequestContext::new("GET", &authed_url));
    let request_context = AuthRequestContext::new(&request_context.method, &authed_url);
    apply_signer_to_url(&request_context, profile)
}

pub fn apply_profile_auth_path_prefix(url: &str, profile: &Profile) -> Result<String> {
    let Some(prefix) = profile.resolved_api_key_path_prefix()? else {
        return Ok(url.to_string());
    };

    let mut parsed = url::Url::parse(url)
        .with_context(|| format!("Invalid endpoint URL for auth path prefix: {}", url))?;
    let path = parsed.path();
    if path == prefix || path.starts_with(&format!("{}/", prefix)) {
        return Ok(parsed.to_string());
    }

    let suffix = if path == "/" {
        String::new()
    } else {
        path.to_string()
    };
    parsed.set_path(&format!("{}{}", prefix, suffix));
    Ok(parsed.to_string())
}
