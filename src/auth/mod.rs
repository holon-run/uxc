//! Authentication storage and resolution.
//!
//! Credentials are stored in `~/.uxc/credentials.json`.
//! Endpoint-to-credential bindings are stored in `~/.uxc/auth_bindings.json`.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub mod injected_env;
pub mod oauth;
pub mod oauth_sessions;

/// Default auth directory relative to home directory.
pub const DEFAULT_AUTH_DIR: &str = ".uxc";
/// Credentials file name.
pub const CREDENTIALS_FILE: &str = "credentials.json";
/// Endpoint binding file name.
pub const AUTH_BINDINGS_FILE: &str = "auth_bindings.json";

const CREDENTIALS_FILE_ENV: &str = "UXC_CREDENTIALS_FILE";
const AUTH_BINDINGS_FILE_ENV: &str = "UXC_AUTH_BINDINGS_FILE";
// The profile data model and pure request-auth helpers now live in the
// lightweight `uxc-mcp` kernel crate; re-export them so existing call sites
// keep using `crate::auth::Profile` and friends unchanged.
#[allow(unused_imports)]
use uxc_mcp::profile::*;
#[allow(unused_imports)]
pub use uxc_mcp::profile::{
    apply_auth_to_request, apply_profile_auth_to_operation_url, apply_profile_auth_to_request,
    apply_profile_auth_to_url, parse_field_source, parse_field_spec,
    resolve_profile_operation_request_auth, resolve_profile_request_auth,
    resolve_profile_request_auth_with_context, validate_auth_headers,
    validate_auth_path_prefix_template, validate_auth_query_params, validate_field_name,
    validate_signer_config, validate_token_bootstrap_config, AuthHeader, AuthQueryParam,
    AuthRequestContext, AuthSignerConfig, AuthType, HmacQuerySignerConfig, JwtBearerClaimsConfig,
    JwtBearerSignerConfig, JwtRequestClaimConfig, JwtRequestClaimFormat, JwtSignerAlgorithm,
    JwtTimeClaimValue, OAuthFlow, OAuthProfile, Profile, QueryCanonicalization,
    QueryCanonicalizationMode, ResolvedRequestAuth, SecretSource, SignatureEncoding,
    SignerAlgorithm, SignerValuePlacement, TimestampUnit, TokenBootstrapConfig,
    TokenBootstrapState, BASIC_PASSWORD_FIELD_NAMES, PRIMARY_SECRET_FIELD,
};
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CredentialsDocument {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    credentials: HashMap<String, StoredCredential>,
}

fn default_version() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredCredential {
    #[serde(default)]
    auth_type: AuthType,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    oauth: Option<OAuthProfile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bootstrap: Option<TokenBootstrapConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bootstrap_state: Option<TokenBootstrapState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    secret_source: Option<SecretSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    api_key: Option<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    fields: HashMap<String, SecretSource>,
    // auth_headers persistence is handled by serde derives on AuthHeader.
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_headers: Option<Vec<AuthHeader>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_query_params: Option<Vec<AuthQueryParam>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_path_prefix: Option<String>,
}

impl StoredCredential {
    fn from_runtime(profile: &Profile) -> Self {
        let secret_source = if profile.auth_type == AuthType::OAuth {
            None
        } else if profile.bootstrap.is_some() {
            profile.secret_source.clone()
        } else {
            profile.secret_source.clone().or_else(|| {
                Some(SecretSource::Literal {
                    value: profile.api_key.clone(),
                })
            })
        };

        let api_key = if profile.auth_type == AuthType::OAuth {
            profile
                .oauth
                .as_ref()
                .and_then(|oauth| oauth.access_token.clone())
        } else {
            None
        };

        Self {
            auth_type: profile.auth_type.clone(),
            description: profile.description.clone(),
            oauth: profile.oauth.clone(),
            bootstrap: profile.bootstrap.clone(),
            bootstrap_state: profile.bootstrap_state.clone(),
            secret_source,
            api_key,
            fields: profile.fields.clone(),
            auth_headers: profile.auth_headers.clone(),
            auth_query_params: profile.auth_query_params.clone(),
            auth_path_prefix: profile.auth_path_prefix.clone(),
        }
    }

    fn to_runtime(&self, name: &str) -> Profile {
        let secret_source = if self.auth_type == AuthType::OAuth {
            None
        } else {
            self.secret_source.clone().or_else(|| {
                self.api_key.as_ref().map(|value| SecretSource::Literal {
                    value: value.clone(),
                })
            })
        };

        let mut profile = Profile {
            api_key: String::new(),
            auth_type: self.auth_type.clone(),
            description: self.description.clone(),
            oauth: self.oauth.clone(),
            bootstrap: self.bootstrap.clone(),
            bootstrap_state: self.bootstrap_state.clone(),
            name: Some(name.to_string()),
            secret_source,
            fields: self.fields.clone(),
            auth_headers: self.auth_headers.clone(),
            auth_query_params: self.auth_query_params.clone(),
            auth_path_prefix: self.auth_path_prefix.clone(),
            signer: None,
        };

        if profile.auth_type == AuthType::OAuth {
            profile.api_key = profile
                .oauth
                .as_ref()
                .and_then(|oauth| oauth.access_token.clone())
                .or_else(|| self.api_key.clone())
                .unwrap_or_default();
        } else if let Some(state) = &profile.bootstrap_state {
            profile.api_key = state.access_token.clone();
        } else if let Some(SecretSource::Literal { value }) = &profile.secret_source {
            profile.api_key = value.clone();
        }

        profile
    }
}

/// Credentials collection.
#[derive(Debug, Clone)]
pub struct Profiles {
    pub profiles: HashMap<String, Profile>,
}

impl Default for Profiles {
    fn default() -> Self {
        Self::new()
    }
}

impl Profiles {
    /// Create a new empty credentials collection.
    pub fn new() -> Self {
        Self {
            profiles: HashMap::new(),
        }
    }

    /// Resolve credentials file path.
    fn profiles_path() -> Result<PathBuf> {
        if let Some(path) = std::env::var_os(CREDENTIALS_FILE_ENV) {
            return Ok(PathBuf::from(path));
        }

        Ok(auth_base_dir()?.join(CREDENTIALS_FILE))
    }

    /// Load credentials from disk.
    pub fn load_profiles() -> Result<Self> {
        let path = Self::profiles_path()?;

        if !path.exists() {
            return Ok(Self::new());
        }

        let contents = fs::read_to_string(&path)
            .with_context(|| format!("Failed to read credentials file: {:?}", path))?;

        let document: CredentialsDocument = serde_json::from_str(&contents)
            .with_context(|| format!("Failed to parse credentials file: {:?}", path))?;

        let profiles = document
            .credentials
            .iter()
            .map(|(name, stored)| (name.clone(), stored.to_runtime(name)))
            .collect();

        Ok(Self { profiles })
    }

    /// Save credentials to disk.
    pub fn save_profiles(&self) -> Result<()> {
        let path = Self::profiles_path()?;

        if let Some(parent) = path.parent() {
            if !parent.exists() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("Failed to create auth directory: {:?}", parent))?;
            }
        }

        let credentials = self
            .profiles
            .iter()
            .map(|(name, profile)| (name.clone(), StoredCredential::from_runtime(profile)))
            .collect();

        let document = CredentialsDocument {
            version: 1,
            credentials,
        };

        let json = serde_json::to_string_pretty(&document)
            .context("Failed to serialize credentials to JSON")?;

        write_secure_auth_file(&path, &json, "credentials")?;

        Ok(())
    }

    /// Get a credential by ID.
    pub fn get_profile(&self, name: &str) -> Result<&Profile> {
        self.profiles.get(name).context(format!(
            "Credential '{}' not found. Available credentials: {}",
            name,
            self.list_names()
        ))
    }

    /// Validate a credential ID.
    pub fn validate_profile_name(name: &str) -> Result<()> {
        if name.is_empty() {
            anyhow::bail!("Credential ID cannot be empty");
        }

        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            anyhow::bail!(
                "Credential ID '{}' contains invalid characters. Allowed: letters, digits, '_', '-'",
                name
            );
        }

        if name
            .chars()
            .next()
            .map(|c| c.is_ascii_digit())
            .unwrap_or(false)
        {
            anyhow::bail!("Credential ID '{}' cannot start with a digit", name);
        }

        Ok(())
    }

    /// Set a credential.
    pub fn set_profile(&mut self, name: String, mut profile: Profile) -> Result<()> {
        Self::validate_profile_name(&name)?;
        profile.name = Some(name.clone());
        self.profiles.insert(name, profile);
        Ok(())
    }

    /// Remove a credential.
    pub fn remove_profile(&mut self, name: &str) -> Result<()> {
        self.profiles
            .remove(name)
            .context(format!("Credential '{}' not found", name))?;
        Ok(())
    }

    /// List all credential IDs.
    pub fn list_names(&self) -> String {
        let mut names: Vec<_> = self.profiles.keys().cloned().collect();
        names.sort();
        names.join(", ")
    }

    /// Get all credential IDs.
    pub fn profile_names(&self) -> Vec<String> {
        let mut names: Vec<_> = self.profiles.keys().cloned().collect();
        names.sort();
        names
    }

    /// Check if a credential exists.
    pub fn has_profile(&self, name: &str) -> bool {
        self.profiles.contains_key(name)
    }

    /// Get credential count.
    #[allow(dead_code)]
    pub fn count(&self) -> usize {
        self.profiles.len()
    }
}

/// Endpoint auth binding rule.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthBindingRule {
    pub id: String,
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheme: Option<String>,
    pub credential: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signer: Option<AuthSignerConfig>,
    #[serde(default)]
    pub priority: i32,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AuthBindingsDocument {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    bindings: Vec<AuthBindingRule>,
}

/// Endpoint binding collection.
#[derive(Debug, Clone, Default)]
pub struct AuthBindings {
    pub bindings: Vec<AuthBindingRule>,
}

impl AuthBindings {
    pub fn new() -> Self {
        Self {
            bindings: Vec::new(),
        }
    }

    fn bindings_path() -> Result<PathBuf> {
        if let Some(path) = std::env::var_os(AUTH_BINDINGS_FILE_ENV) {
            return Ok(PathBuf::from(path));
        }

        Ok(auth_base_dir()?.join(AUTH_BINDINGS_FILE))
    }

    pub fn load_bindings() -> Result<Self> {
        let path = Self::bindings_path()?;
        if !path.exists() {
            return Ok(Self::new());
        }

        let contents = fs::read_to_string(&path)
            .with_context(|| format!("Failed to read auth bindings file: {:?}", path))?;

        let document: AuthBindingsDocument = serde_json::from_str(&contents)
            .with_context(|| format!("Failed to parse auth bindings file: {:?}", path))?;

        Ok(Self {
            bindings: document.bindings,
        })
    }

    pub fn save_bindings(&self) -> Result<()> {
        let path = Self::bindings_path()?;

        if let Some(parent) = path.parent() {
            if !parent.exists() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("Failed to create auth directory: {:?}", parent))?;
            }
        }

        let document = AuthBindingsDocument {
            version: 1,
            bindings: self.bindings.clone(),
        };
        let json = serde_json::to_string_pretty(&document)
            .context("Failed to serialize auth bindings to JSON")?;

        write_secure_auth_file(&path, &json, "auth bindings")?;

        Ok(())
    }

    pub fn add_binding(&mut self, mut rule: AuthBindingRule) -> Result<()> {
        validate_binding_id(&rule.id)?;
        if self.bindings.iter().any(|item| item.id == rule.id) {
            anyhow::bail!("Binding '{}' already exists", rule.id);
        }
        if let Some(signer) = &rule.signer {
            validate_signer_config(signer)?;
        }

        rule.host = rule.host.trim().to_ascii_lowercase();
        if let Some(scheme) = &rule.scheme {
            rule.scheme = Some(scheme.trim().to_ascii_lowercase());
        }
        if let Some(prefix) = &rule.path_prefix {
            rule.path_prefix = Some(normalize_path_prefix(prefix));
        }

        self.bindings.push(rule);
        Ok(())
    }

    pub fn remove_binding(&mut self, id: &str) -> Result<()> {
        let before = self.bindings.len();
        self.bindings.retain(|rule| rule.id != id);
        if self.bindings.len() == before {
            anyhow::bail!("Binding '{}' not found", id);
        }
        Ok(())
    }

    pub fn matching_rule(&self, endpoint: &str) -> Option<&AuthBindingRule> {
        let target = url::Url::parse(endpoint).ok()?;
        let host = target.host_str()?.to_ascii_lowercase();
        let scheme = target.scheme().to_ascii_lowercase();
        let path = target.path();

        self.bindings
            .iter()
            .filter(|rule| rule.enabled)
            .filter(|rule| rule.host.eq_ignore_ascii_case(&host))
            .filter(|rule| {
                rule.scheme
                    .as_ref()
                    .map(|s| s.eq_ignore_ascii_case(&scheme))
                    .unwrap_or(true)
            })
            .filter(|rule| {
                rule.path_prefix
                    .as_ref()
                    .map(|prefix| path.starts_with(prefix))
                    .unwrap_or(true)
            })
            .max_by(compare_binding_rules)
    }
}

fn compare_binding_rules(a: &&AuthBindingRule, b: &&AuthBindingRule) -> Ordering {
    let pa = a.priority;
    let pb = b.priority;
    if pa != pb {
        return pa.cmp(&pb);
    }

    let la = a.path_prefix.as_ref().map_or(0usize, |value| value.len());
    let lb = b.path_prefix.as_ref().map_or(0usize, |value| value.len());
    if la != lb {
        return la.cmp(&lb);
    }

    a.id.cmp(&b.id)
}

fn normalize_path_prefix(prefix: &str) -> String {
    let trimmed = prefix.trim();
    if trimmed.is_empty() {
        return "/".to_string();
    }
    if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{}", trimmed)
    }
}

fn validate_binding_id(id: &str) -> Result<()> {
    if id.is_empty() {
        anyhow::bail!("Binding ID cannot be empty");
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        anyhow::bail!(
            "Binding ID '{}' contains invalid characters. Allowed: letters, digits, '_', '-'",
            id
        );
    }
    Ok(())
}

/// Resolve auth credential for endpoint.
pub fn resolve_auth_for_endpoint(
    endpoint: &str,
    explicit_credential: Option<String>,
) -> Result<Option<Profile>> {
    let profiles = Profiles::load_profiles()?;

    if let Some(id) = explicit_credential {
        let profile = profiles.get_profile(&id)?.clone().materialize_runtime()?;
        validate_ready(&profile)?;
        return Ok(Some(profile));
    }

    let bindings = AuthBindings::load_bindings()?;
    let Some(rule) = bindings.matching_rule(endpoint) else {
        return Ok(None);
    };

    let profile = profiles
        .get_profile(&rule.credential)
        .with_context(|| {
            format!(
                "Binding '{}' references missing credential '{}'",
                rule.id, rule.credential
            )
        })?
        .clone()
        .materialize_runtime()?;
    let mut profile = profile;
    profile.signer = rule.signer.clone();

    validate_ready(&profile)?;
    Ok(Some(profile))
}

pub fn persist_profile_if_named(profile: &Profile) -> Result<()> {
    let Some(name) = profile
        .name
        .as_ref()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    else {
        return Ok(());
    };

    let mut profiles = Profiles::load_profiles()?;
    if !profiles.has_profile(name) {
        return Ok(());
    }

    profiles.set_profile(name.to_string(), profile.clone())?;
    profiles.save_profiles()?;
    Ok(())
}

fn current_unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn truncate_error_text(value: &str) -> String {
    const MAX_LEN: usize = 512;
    let truncated: String = value.chars().take(MAX_LEN).collect();
    if truncated.len() == value.len() {
        truncated
    } else {
        format!("{}...", truncated)
    }
}

fn json_pointer_string<'a>(value: &'a JsonValue, pointer: &str, label: &str) -> Result<&'a str> {
    value
        .pointer(pointer)
        .and_then(|item| item.as_str())
        .with_context(|| format!("Missing string {} at JSON pointer '{}'", label, pointer))
}

fn json_pointer_i64(value: &JsonValue, pointer: &str, label: &str) -> Result<i64> {
    let target = value
        .pointer(pointer)
        .with_context(|| format!("Missing {} at JSON pointer '{}'", label, pointer))?;
    if let Some(number) = target.as_i64() {
        return Ok(number);
    }
    if let Some(number) = target.as_u64() {
        return i64::try_from(number)
            .with_context(|| format!("{} at '{}' is too large", label, pointer));
    }
    if let Some(text) = target.as_str() {
        return text
            .parse::<i64>()
            .with_context(|| format!("{} at '{}' is not a valid integer", label, pointer));
    }
    anyhow::bail!(
        "{} at '{}' must be a number or numeric string",
        label,
        pointer
    )
}

/// Force refresh a bootstrap-backed bearer token using the configured token endpoint.
pub async fn refresh_bootstrap_profile(
    profile: &mut Profile,
    client: &reqwest::Client,
) -> Result<bool> {
    let Some(config) = profile.bootstrap.clone() else {
        return Ok(false);
    };

    if profile.auth_type != AuthType::Bearer {
        anyhow::bail!(
            "Token bootstrap is only supported for bearer credentials, not '{}'",
            profile.auth_type
        );
    }

    validate_token_bootstrap_config(&config)?;

    let rendered_body = render_template(
        &config.request_json,
        profile,
        "token bootstrap request body",
    )?;
    let body: JsonValue = serde_json::from_str(&rendered_body).with_context(|| {
        format!(
            "Rendered token bootstrap request body is not valid JSON: {}",
            rendered_body
        )
    })?;

    let mut request = client.post(&config.token_endpoint);
    for header in &config.headers {
        request = request.header(&header.name, header.render_value(profile)?);
    }

    let response = request
        .json(&body)
        .send()
        .await
        .context("Token bootstrap request failed")?;
    let status = response.status();
    let response_text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!(
            "Token bootstrap request failed with status {}: {}",
            status,
            truncate_error_text(&response_text)
        );
    }

    let response_json: JsonValue = serde_json::from_str(&response_text).with_context(|| {
        format!(
            "Token bootstrap response is not valid JSON: {}",
            truncate_error_text(&response_text)
        )
    })?;

    if let (Some(pointer), Some(expected)) = (
        config.success_code_pointer.as_ref(),
        config.success_code_value.as_ref(),
    ) {
        let actual = response_json
            .pointer(pointer)
            .with_context(|| format!("Missing success code at JSON pointer '{}'", pointer))?;
        let expected_value: JsonValue = serde_json::from_str(expected).with_context(|| {
            format!(
                "Invalid configured success-code JSON literal '{}'",
                expected
            )
        })?;
        if actual != &expected_value {
            anyhow::bail!(
                "Token bootstrap response indicated failure at '{}': expected {}, got {}",
                pointer,
                expected_value,
                actual
            );
        }
    }

    let access_token =
        json_pointer_string(&response_json, &config.access_token_pointer, "access token")?;
    let expires_in = json_pointer_i64(&response_json, &config.expires_in_pointer, "expires_in")?;
    let token_type = config
        .token_type_pointer
        .as_ref()
        .and_then(|pointer| response_json.pointer(pointer))
        .and_then(|item| item.as_str())
        .map(str::to_string);

    profile.bootstrap_state = Some(TokenBootstrapState {
        access_token: access_token.to_string(),
        token_type,
        expires_at: Some(current_unix_timestamp() + expires_in),
    });
    profile.api_key = access_token.to_string();

    Ok(true)
}

/// Refresh a bootstrap-backed bearer token only when it is missing or near expiry.
pub async fn maybe_refresh_bootstrap_profile(
    profile: &mut Profile,
    client: &reqwest::Client,
) -> Result<bool> {
    let Some(config) = profile.bootstrap.as_ref() else {
        return Ok(false);
    };

    let should_refresh = match profile.bootstrap_state.as_ref() {
        Some(state) if !state.access_token.is_empty() => match state.expires_at {
            Some(expires_at) => {
                expires_at <= current_unix_timestamp() + config.refresh_skew_seconds
            }
            None => false,
        },
        _ => true,
    };

    if !should_refresh {
        if let Some(state) = &profile.bootstrap_state {
            profile.api_key = state.access_token.clone();
        }
        return Ok(false);
    }

    refresh_bootstrap_profile(profile, client).await
}

/// Refresh an effective auth profile, supporting either OAuth or bootstrap-backed bearer auth.
pub async fn refresh_effective_auth_profile(
    profile: &mut Profile,
    client: &reqwest::Client,
    force: bool,
    oauth_skew_seconds: i64,
    endpoint_hint: Option<&str>,
) -> Result<bool> {
    if profile.auth_type == AuthType::OAuth {
        if force {
            oauth::refresh_oauth_profile(profile, client, endpoint_hint).await?;
            return Ok(true);
        }
        return oauth::maybe_refresh_oauth_profile(
            profile,
            client,
            oauth_skew_seconds,
            endpoint_hint,
        )
        .await;
    }

    if profile.auth_type == AuthType::Bearer && profile.has_bootstrap_config() {
        if force {
            return refresh_bootstrap_profile(profile, client).await;
        }
        return maybe_refresh_bootstrap_profile(profile, client).await;
    }

    Ok(false)
}

/// Return whether a profile supports automatic refresh/retry behavior.
pub fn supports_refresh_retry(profile: Option<&Profile>) -> bool {
    profile.is_some_and(|active| {
        active.auth_type == AuthType::OAuth
            || (active.auth_type == AuthType::Bearer && active.has_bootstrap_config())
    })
}

fn validate_ready(profile: &Profile) -> Result<()> {
    match profile.auth_type {
        AuthType::OAuth => {
            if profile
                .oauth
                .as_ref()
                .and_then(|oauth| oauth.access_token.as_ref())
                .is_none()
            {
                anyhow::bail!("OAuth credential is missing access token. Run `uxc auth oauth login <credential_id> ...`");
            }
        }
        AuthType::ApiKey => {
            let requires_primary_secret = if profile.has_custom_api_key_headers()
                || profile.has_custom_api_key_query_params()
                || profile.has_custom_api_key_path_prefix()
            {
                profile.api_key_injections_require_secret()
            } else {
                profile.signer.is_none()
            };
            if !requires_primary_secret {
                return Ok(());
            }
            if profile.api_key.is_empty() {
                anyhow::bail!(
                    "Credential '{}' does not have a usable secret. Set it with --secret, --secret-env, or --secret-op.",
                    profile.name.as_deref().unwrap_or("unknown"),
                );
            }
        }
        AuthType::Basic => {
            if profile.api_key.is_empty()
                && !profile.has_bootstrap_config()
                && !profile.has_basic_password_field()
            {
                anyhow::bail!(
                    "Credential '{}' does not have a usable secret. Set it with --secret, --secret-env, --secret-op, or a password/app_password field.",
                    profile.name.as_deref().unwrap_or("unknown"),
                );
            }
        }
        _ => {
            if profile.api_key.is_empty() && !profile.has_bootstrap_config() {
                anyhow::bail!(
                    "Credential '{}' does not have a usable secret. Set it with --secret, --secret-env, or --secret-op.",
                    profile.name.as_deref().unwrap_or("unknown"),
                );
            }
        }
    }

    Ok(())
}

#[allow(dead_code)]
/// Get home directory.
pub(crate) fn auth_base_dir() -> Result<PathBuf> {
    let home = dirs::home_dir().context("Could not determine home directory")?;
    Ok(home.join(DEFAULT_AUTH_DIR))
}

pub(crate) fn write_secure_auth_file(
    path: &std::path::Path,
    contents: &str,
    label: &str,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.exists() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create auth directory: {:?}", parent))?;
        }
    }

    let temp_path = temporary_auth_file_path(path);
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }

    let mut file = options
        .open(&temp_path)
        .with_context(|| format!("Failed to create temporary {} file: {:?}", label, temp_path))?;
    file.write_all(contents.as_bytes())
        .with_context(|| format!("Failed to write temporary {} file: {:?}", label, temp_path))?;
    file.sync_all()
        .with_context(|| format!("Failed to sync temporary {} file: {:?}", label, temp_path))?;
    drop(file);

    if let Err(rename_err) = fs::rename(&temp_path, path) {
        #[cfg(windows)]
        {
            if path.exists() {
                fs::remove_file(path).with_context(|| {
                    format!(
                        "Failed to remove existing {} file before replace: {:?}",
                        label, path
                    )
                })?;
            }
            if let Err(retry_err) = fs::rename(&temp_path, path) {
                let _ = fs::remove_file(&temp_path);
                return Err(retry_err).with_context(|| {
                    format!(
                        "Failed to replace {} file on Windows: temp={:?}, target={:?}",
                        label, temp_path, path
                    )
                });
            }
        }
        #[cfg(not(windows))]
        {
            let _ = fs::remove_file(&temp_path);
            return Err(rename_err).with_context(|| {
                format!(
                    "Failed to atomically replace {} file: temp={:?}, target={:?}",
                    label, temp_path, path
                )
            });
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).with_context(|| {
            format!(
                "Failed to set secure permissions on {} file: {:?}",
                label, path
            )
        })?;
    }

    Ok(())
}

pub fn temporary_auth_file_path(path: &std::path::Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("auth-file");
    let pid = std::process::id();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();

    for nonce in 0..64u32 {
        let candidate = parent.join(format!(".{}.{}.{}.{}.tmp", filename, pid, now, nonce));
        if !candidate.exists() {
            return candidate;
        }
    }

    parent.join(format!(".{}.{}.{}.tmp", filename, pid, now))
}

pub fn auth_profile_to_metadata(
    profile: &Profile,
) -> Result<tonic::metadata::MetadataMap, anyhow::Error> {
    use base64::Engine;

    if matches!(profile.signer, Some(AuthSignerConfig::JwtBearerV1(_))) {
        anyhow::bail!("jwt_bearer_v1 signer is only supported for HTTP-style requests");
    }

    let mut metadata = tonic::metadata::MetadataMap::new();

    match profile.auth_type {
        AuthType::Bearer | AuthType::OAuth => {
            let value =
                tonic::metadata::MetadataValue::try_from(&format!("Bearer {}", profile.api_key))
                    .map_err(|_| {
                        anyhow::anyhow!("Invalid token: contains invalid metadata characters")
                    })?;
            metadata.insert("authorization", value);
        }
        AuthType::ApiKey => {
            for (name, value) in profile.resolved_api_key_headers()? {
                let key =
                    tonic::metadata::MetadataKey::from_bytes(name.as_bytes()).map_err(|_| {
                        anyhow::anyhow!("Invalid metadata key '{}' for api_key auth", name)
                    })?;
                let value =
                    tonic::metadata::MetadataValue::try_from(value.as_str()).map_err(|_| {
                        anyhow::anyhow!(
                            "Invalid API key value: contains invalid metadata characters"
                        )
                    })?;
                metadata.insert(key, value);
            }
        }
        AuthType::Basic => {
            let parts: Vec<&str> = profile.api_key.splitn(2, ':').collect();
            let creds = if parts.len() == 2 {
                base64::engine::general_purpose::STANDARD
                    .encode(format!("{}:{}", parts[0], parts[1]))
            } else {
                base64::engine::general_purpose::STANDARD.encode(format!("{}:", profile.api_key))
            };
            let value = tonic::metadata::MetadataValue::try_from(&format!("Basic {}", creds))
                .map_err(|_| {
                    anyhow::anyhow!(
                        "Invalid Basic auth credentials: contains invalid metadata characters"
                    )
                })?;
            metadata.insert("authorization", value);
        }
    }

    Ok(metadata)
}

/// Convert auth credential to tonic metadata map for gRPC.
#[allow(dead_code)]
pub fn auth_to_metadata(
    auth_type: &AuthType,
    api_key: &str,
) -> Result<tonic::metadata::MetadataMap, anyhow::Error> {
    let profile = Profile::new(api_key.to_string(), auth_type.clone());
    auth_profile_to_metadata(&profile)
}

mod dirs {
    use std::path::PathBuf;

    pub fn home_dir() -> Option<PathBuf> {
        if let Some(home) = std::env::var_os("HOME") {
            return Some(PathBuf::from(home));
        }

        #[cfg(windows)]
        {
            if let Some(user_profile) = std::env::var_os("USERPROFILE") {
                return Some(PathBuf::from(user_profile));
            }

            if let Some(home_drive) = std::env::var_os("HOMEDRIVE") {
                if let Some(home_path) = std::env::var_os("HOMEPATH") {
                    let mut path = PathBuf::from(&home_drive);
                    path.push(&home_path);
                    return Some(path);
                }
            }
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use std::str::FromStr;

    // Test-only Ed25519 key for signer unit tests. Never used in production.
    const TEST_ED25519_PRIVATE_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEIFM839r6dC+FQ4zIFCwogFaLq3ugAG4cxQWjSZZu6Cxl\n-----END PRIVATE KEY-----";
    const TEST_ES256_PRIVATE_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgpWsEiqimFdiYZyDP\n0tyAOpMx4W4YpC/fsqAtcj90yquhRANCAASH6pTYTxls0Sj9ZeyT1RIaTdpQFSsf\nNwUHJreaOvjUNfMRbRCN0+lUg8lRhc2RlDMLoi5VNVGaTtZ3CTe/U0I4\n-----END PRIVATE KEY-----";
    const TEST_ES256_PRIVATE_KEY_SEC1_PEM: &str = "-----BEGIN EC PRIVATE KEY-----\nMHcCAQEEIP6dPQK74/q+uTeZSe0h5uNWANmC2qIEGlGx/Lf3x3IzoAoGCCqGSM49\nAwEHoUQDQgAE6OM9q29cYG1/cqtNR63y/EXHz8DAbURsvlgmbqXfUvbEcF5FaDAo\nahW4EcG+6Jc2bkdWpiJtTT6hnoPpHok6KA==\n-----END EC PRIVATE KEY-----";

    fn decode_jwt_part(part: &str) -> JsonValue {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(part)
            .expect("jwt part should be base64url");
        serde_json::from_slice(&bytes).expect("jwt part should be valid json")
    }

    fn decode_jwt(token: &str) -> (JsonValue, JsonValue) {
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3, "jwt should have 3 parts");
        (decode_jwt_part(parts[0]), decode_jwt_part(parts[1]))
    }

    #[test]
    fn test_profile_default() {
        let profile = Profile::new("test-key".to_string(), AuthType::Bearer);
        assert_eq!(profile.api_key, "test-key");
        assert_eq!(profile.auth_type, AuthType::Bearer);
        assert!(profile.description.is_none());
    }

    #[test]
    fn test_profile_with_description() {
        let profile = Profile::new("test-key".to_string(), AuthType::ApiKey)
            .with_description("Test profile".to_string());
        assert_eq!(profile.description, Some("Test profile".to_string()));
    }

    #[test]
    fn test_env_sourced_secret_refs_describes_primary_and_fields() {
        let mut profile = Profile::new("test-key".to_string(), AuthType::ApiKey);
        profile.secret_source = Some(SecretSource::Env {
            key: "DEMO_TOKEN".to_string(),
        });
        profile.fields.insert(
            "password".to_string(),
            SecretSource::Env {
                key: "IMAP_PASSWORD".to_string(),
            },
        );
        profile.fields.insert(
            "literal_field".to_string(),
            SecretSource::Literal {
                value: "plain".to_string(),
            },
        );
        assert_eq!(
            profile.env_sourced_secret_refs(),
            vec![
                "secret (env DEMO_TOKEN)".to_string(),
                "field 'password' (env IMAP_PASSWORD)".to_string(),
            ]
        );
    }

    #[test]
    fn test_env_sourced_secret_refs_empty_for_non_env_sources() {
        let mut profile = Profile::new("test-key".to_string(), AuthType::ApiKey);
        profile.fields.insert(
            "api_key".to_string(),
            SecretSource::Op {
                reference: "op://vault/demo/token".to_string(),
            },
        );
        assert!(profile.env_sourced_secret_refs().is_empty());
    }

    #[test]
    fn test_mask_api_key() {
        let profile = Profile::new("sk-12345678abcdefgh".to_string(), AuthType::Bearer);
        assert_eq!(profile.mask_api_key(), "sk-12345...efgh");
    }

    #[test]
    fn test_mask_short_api_key() {
        let profile = Profile::new("short".to_string(), AuthType::Bearer);
        assert_eq!(profile.mask_api_key(), "*****");
    }

    #[test]
    fn test_auth_type_from_str() {
        assert_eq!(AuthType::from_str("bearer").unwrap(), AuthType::Bearer);
        assert_eq!(AuthType::from_str("BEARER").unwrap(), AuthType::Bearer);
        assert_eq!(AuthType::from_str("api_key").unwrap(), AuthType::ApiKey);
        assert_eq!(AuthType::from_str("basic").unwrap(), AuthType::Basic);
        assert_eq!(AuthType::from_str("oauth").unwrap(), AuthType::OAuth);
        assert!(AuthType::from_str("invalid").is_err());
    }

    #[test]
    fn test_profiles_new() {
        let profiles = Profiles::new();
        assert_eq!(profiles.count(), 0);
        assert!(!profiles.has_profile("default"));
    }

    #[test]
    fn test_profiles_set_get() {
        let mut profiles = Profiles::new();
        let profile = Profile::new("test-key".to_string(), AuthType::Bearer);

        profiles
            .set_profile("default".to_string(), profile)
            .unwrap();
        assert!(profiles.has_profile("default"));
        assert_eq!(profiles.count(), 1);

        let retrieved = profiles.get_profile("default").unwrap();
        assert_eq!(retrieved.api_key, "test-key");
    }

    #[test]
    fn test_profiles_remove() {
        let mut profiles = Profiles::new();
        let profile = Profile::new("test-key".to_string(), AuthType::Bearer);

        profiles
            .set_profile("default".to_string(), profile)
            .unwrap();
        assert!(profiles.has_profile("default"));

        profiles.remove_profile("default").unwrap();
        assert!(!profiles.has_profile("default"));
        assert_eq!(profiles.count(), 0);
    }

    #[test]
    fn test_profiles_list_names() {
        let mut profiles = Profiles::new();
        profiles
            .set_profile(
                "dev".to_string(),
                Profile::new("key1".to_string(), AuthType::Bearer),
            )
            .unwrap();
        profiles
            .set_profile(
                "prod".to_string(),
                Profile::new("key2".to_string(), AuthType::Bearer),
            )
            .unwrap();

        let names = profiles.profile_names();
        assert_eq!(names, vec!["dev", "prod"]);
        assert_eq!(profiles.list_names(), "dev, prod");
    }

    #[test]
    fn binding_priority_prefers_higher_priority_then_longer_path() {
        let bindings = AuthBindings {
            bindings: vec![
                AuthBindingRule {
                    id: "root".to_string(),
                    host: "api.example.com".to_string(),
                    path_prefix: Some("/".to_string()),
                    scheme: Some("https".to_string()),
                    credential: "a".to_string(),
                    signer: None,
                    priority: 10,
                    enabled: true,
                },
                AuthBindingRule {
                    id: "admin".to_string(),
                    host: "api.example.com".to_string(),
                    path_prefix: Some("/admin".to_string()),
                    scheme: Some("https".to_string()),
                    credential: "b".to_string(),
                    signer: None,
                    priority: 10,
                    enabled: true,
                },
                AuthBindingRule {
                    id: "priority".to_string(),
                    host: "api.example.com".to_string(),
                    path_prefix: Some("/admin".to_string()),
                    scheme: Some("https".to_string()),
                    credential: "c".to_string(),
                    signer: None,
                    priority: 20,
                    enabled: true,
                },
            ],
        };

        let matched = bindings
            .matching_rule("https://api.example.com/admin/users")
            .unwrap();
        assert_eq!(matched.id, "priority");
    }

    #[test]
    fn auth_header_parse_and_render_secret_template() {
        let header = AuthHeader::parse("OK-ACCESS-KEY={{secret}}").unwrap();
        let profile = Profile::new("secret-value".to_string(), AuthType::ApiKey);
        assert_eq!(header.name, "OK-ACCESS-KEY");
        assert_eq!(header.render_value(&profile).unwrap(), "secret-value");
    }

    #[test]
    fn auth_header_render_env_template() {
        std::env::set_var("UXC_TEST_ENV_TEMPLATE", "tenant-1");
        let header = AuthHeader::parse("X-Tenant={{env:UXC_TEST_ENV_TEMPLATE}}").unwrap();
        let profile = Profile::new("unused".to_string(), AuthType::ApiKey);
        assert_eq!(header.render_value(&profile).unwrap(), "tenant-1");
        std::env::remove_var("UXC_TEST_ENV_TEMPLATE");
    }

    #[test]
    fn auth_header_render_field_template() {
        let header = AuthHeader::parse("X-Signing-Key={{field:secret_key}}").unwrap();
        let mut profile = Profile::new("unused".to_string(), AuthType::ApiKey);
        profile
            .set_field_source(
                "secret_key".to_string(),
                SecretSource::Literal {
                    value: "signing-secret".to_string(),
                },
            )
            .unwrap();
        assert_eq!(header.render_value(&profile).unwrap(), "signing-secret");
    }

    #[test]
    fn auth_header_invalid_template_token() {
        let err = AuthHeader::parse("x-test={{unknown}}").unwrap_err();
        assert!(err.to_string().contains("Unsupported template token"));
    }

    #[test]
    fn auth_query_param_parse_and_render_secret_template() {
        let param = AuthQueryParam::parse("apiKey={{secret}}").unwrap();
        let profile = Profile::new("secret-value".to_string(), AuthType::ApiKey);
        assert_eq!(param.name, "apiKey");
        assert_eq!(param.render_value(&profile).unwrap(), "secret-value");
    }

    #[test]
    fn auth_query_param_render_env_template() {
        std::env::set_var("UXC_TEST_QUERY_ENV", "workspace-1");
        let param = AuthQueryParam::parse("workspace={{env:UXC_TEST_QUERY_ENV}}").unwrap();
        let profile = Profile::new("unused".to_string(), AuthType::ApiKey);
        assert_eq!(param.render_value(&profile).unwrap(), "workspace-1");
        std::env::remove_var("UXC_TEST_QUERY_ENV");
    }

    #[test]
    fn apply_profile_auth_to_url_replaces_existing_query_param() {
        let mut profile = Profile::new("secret-value".to_string(), AuthType::ApiKey);
        profile.auth_query_params = Some(vec![AuthQueryParam::parse("apiKey={{secret}}").unwrap()]);

        let url = apply_profile_auth_to_url(
            "https://example.com/mcp?apiKey=old&network=ethereum",
            &profile,
        )
        .unwrap();
        assert!(url.contains("apiKey=secret-value"));
        assert!(url.contains("network=ethereum"));
        assert!(!url.contains("apiKey=old"));
    }

    #[test]
    fn resolved_api_key_headers_skip_default_when_query_params_present() {
        let mut profile = Profile::new("secret-value".to_string(), AuthType::ApiKey);
        profile.auth_query_params = Some(vec![AuthQueryParam::parse("apiKey={{secret}}").unwrap()]);
        assert!(profile.resolved_api_key_headers().unwrap().is_empty());
    }

    #[test]
    fn resolved_api_key_headers_skip_default_when_signer_is_present() {
        let mut profile = Profile::new(String::new(), AuthType::ApiKey);
        profile.signer = Some(AuthSignerConfig::HmacQueryV1(HmacQuerySignerConfig {
            algorithm: SignerAlgorithm::HmacSha256,
            signing_field: "secret_key".to_string(),
            key_field: Some("api_key".to_string()),
            key_placement: Some(SignerValuePlacement::Header),
            key_name: Some("X-MBX-APIKEY".to_string()),
            signature_param: "signature".to_string(),
            signature_encoding: SignatureEncoding::Hex,
            timestamp_param: None,
            timestamp_unit: None,
            canonicalization: QueryCanonicalization::default(),
        }));

        assert!(profile.resolved_api_key_headers().unwrap().is_empty());
    }

    #[test]
    fn parse_field_spec_supports_explicit_sources() {
        let (name, source) = parse_field_spec("api_key=env:BINANCE_API_KEY").unwrap();
        assert_eq!(name, "api_key");
        assert_eq!(
            source,
            SecretSource::Env {
                key: "BINANCE_API_KEY".to_string()
            }
        );
    }

    #[test]
    fn apply_profile_auth_to_url_signs_hmac_query_requests() {
        let mut profile = Profile::new("unused".to_string(), AuthType::ApiKey);
        profile
            .set_field_source(
                "secret_key".to_string(),
                SecretSource::Literal {
                    value: "super-secret".to_string(),
                },
            )
            .unwrap();
        profile.signer = Some(AuthSignerConfig::HmacQueryV1(HmacQuerySignerConfig {
            algorithm: SignerAlgorithm::HmacSha256,
            signing_field: "secret_key".to_string(),
            key_field: Some("api_key".to_string()),
            key_placement: Some(SignerValuePlacement::Header),
            key_name: Some("X-MBX-APIKEY".to_string()),
            signature_param: "signature".to_string(),
            signature_encoding: SignatureEncoding::Hex,
            timestamp_param: None,
            timestamp_unit: None,
            canonicalization: QueryCanonicalization {
                mode: QueryCanonicalizationMode::SortByKey,
            },
        }));

        let url = apply_profile_auth_to_url(
            "https://api.binance.com/api/v3/account?recvWindow=5000&symbol=BTCUSDT",
            &profile,
        )
        .unwrap();
        let parsed = url::Url::parse(&url).unwrap();
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        let canonical = canonicalize_pairs(
            &pairs
                .iter()
                .filter(|(name, _)| name != "signature")
                .cloned()
                .collect::<Vec<_>>(),
            &QueryCanonicalizationMode::SortByKey,
        );
        let expected = encode_signature(
            &hmac_sha256("super-secret", encode_query_pairs(&canonical).as_bytes()),
            &SignatureEncoding::Hex,
        );
        assert!(url.contains(&format!("signature={}", expected)));
    }

    #[test]
    fn render_secret_template_rejects_empty_secret() {
        let header = AuthHeader::parse("X-API-Key={{secret}}").unwrap();
        let mut profile = Profile::new(String::new(), AuthType::ApiKey);
        profile.secret_source = Some(SecretSource::Literal {
            value: String::new(),
        });

        let err = header.render_value(&profile).unwrap_err();
        assert!(err.to_string().contains("non-empty secret"));
    }

    #[test]
    fn validate_signer_config_rejects_invalid_field_name() {
        let err = validate_signer_config(&AuthSignerConfig::HmacQueryV1(HmacQuerySignerConfig {
            algorithm: SignerAlgorithm::HmacSha256,
            signing_field: "secret key".to_string(),
            key_field: None,
            key_placement: None,
            key_name: None,
            signature_param: "signature".to_string(),
            signature_encoding: SignatureEncoding::Hex,
            timestamp_param: None,
            timestamp_unit: None,
            canonicalization: QueryCanonicalization::default(),
        }))
        .unwrap_err();

        assert!(err.to_string().contains("Invalid field name"));
    }

    #[test]
    fn validate_signer_config_rejects_invalid_signature_param() {
        let err = validate_signer_config(&AuthSignerConfig::HmacQueryV1(HmacQuerySignerConfig {
            algorithm: SignerAlgorithm::HmacSha256,
            signing_field: "secret_key".to_string(),
            key_field: None,
            key_placement: None,
            key_name: None,
            signature_param: "bad=name".to_string(),
            signature_encoding: SignatureEncoding::Hex,
            timestamp_param: None,
            timestamp_unit: None,
            canonicalization: QueryCanonicalization::default(),
        }))
        .unwrap_err();

        assert!(err.to_string().contains("Invalid query param name"));
    }

    #[test]
    fn validate_signer_config_requires_complete_key_injection_triplet() {
        let err = validate_signer_config(&AuthSignerConfig::HmacQueryV1(HmacQuerySignerConfig {
            algorithm: SignerAlgorithm::HmacSha256,
            signing_field: "secret_key".to_string(),
            key_field: Some("api_key".to_string()),
            key_placement: Some(SignerValuePlacement::Header),
            key_name: None,
            signature_param: "signature".to_string(),
            signature_encoding: SignatureEncoding::Hex,
            timestamp_param: None,
            timestamp_unit: None,
            canonicalization: QueryCanonicalization::default(),
        }))
        .unwrap_err();

        assert!(err.to_string().contains("set together"));
    }

    #[test]
    fn validate_ready_allows_signer_only_api_key_credentials() {
        let mut profile = Profile::new(String::new(), AuthType::ApiKey);
        profile
            .set_field_source(
                "secret_key".to_string(),
                SecretSource::Literal {
                    value: "super-secret".to_string(),
                },
            )
            .unwrap();
        profile.signer = Some(AuthSignerConfig::HmacQueryV1(HmacQuerySignerConfig {
            algorithm: SignerAlgorithm::HmacSha256,
            signing_field: "secret_key".to_string(),
            key_field: None,
            key_placement: None,
            key_name: None,
            signature_param: "signature".to_string(),
            signature_encoding: SignatureEncoding::Hex,
            timestamp_param: Some("timestamp".to_string()),
            timestamp_unit: Some(TimestampUnit::Milliseconds),
            canonicalization: QueryCanonicalization::default(),
        }));

        validate_ready(&profile).unwrap();
    }

    #[test]
    fn has_basic_password_field_detects_password_class_fields() {
        let mut profile = Profile::new(String::new(), AuthType::Basic);
        assert!(!profile.has_basic_password_field());

        profile
            .set_field_source(
                "username".to_string(),
                SecretSource::Literal {
                    value: "user@example.com".to_string(),
                },
            )
            .unwrap();
        assert!(!profile.has_basic_password_field());

        profile
            .set_field_source(
                "app_password".to_string(),
                SecretSource::Literal {
                    value: "pw".to_string(),
                },
            )
            .unwrap();
        assert!(profile.has_basic_password_field());
    }

    #[test]
    fn validate_ready_accepts_basic_password_fields_as_usable_secret() {
        for field_name in ["password", "app_password"] {
            let mut profile = Profile::new(String::new(), AuthType::Basic);
            profile.name = Some("email-basic".to_string());
            profile
                .set_field_source(
                    "username".to_string(),
                    SecretSource::Literal {
                        value: "user@example.com".to_string(),
                    },
                )
                .unwrap();
            profile
                .set_field_source(
                    field_name.to_string(),
                    SecretSource::Literal {
                        value: "pw".to_string(),
                    },
                )
                .unwrap();
            let profile = profile.materialize_runtime().unwrap();
            validate_ready(&profile).unwrap();
        }
    }

    #[test]
    fn validate_ready_rejects_basic_without_any_secret() {
        let mut profile = Profile::new(String::new(), AuthType::Basic);
        profile.name = Some("email-basic".to_string());
        profile
            .set_field_source(
                "username".to_string(),
                SecretSource::Literal {
                    value: "user@example.com".to_string(),
                },
            )
            .unwrap();
        let profile = profile.materialize_runtime().unwrap();
        let err = validate_ready(&profile).unwrap_err();
        assert!(err.to_string().contains("usable secret"));
        assert!(err.to_string().contains("password/app_password field"));
    }

    #[test]
    fn validate_ready_does_not_extend_password_fields_to_bearer() {
        let mut profile = Profile::new(String::new(), AuthType::Bearer);
        profile
            .set_field_source(
                "password".to_string(),
                SecretSource::Literal {
                    value: "pw".to_string(),
                },
            )
            .unwrap();
        let profile = profile.materialize_runtime().unwrap();
        let err = validate_ready(&profile).unwrap_err();
        assert!(err.to_string().contains("usable secret"));
    }

    #[test]
    fn apply_profile_auth_to_url_signs_ed25519_query_requests() {
        let mut profile = Profile::new("unused".to_string(), AuthType::ApiKey);
        profile
            .set_field_source(
                "private_key".to_string(),
                SecretSource::Literal {
                    value: TEST_ED25519_PRIVATE_KEY_PEM.to_string(),
                },
            )
            .unwrap();
        profile.signer = Some(AuthSignerConfig::Ed25519QueryV1(Ed25519QuerySignerConfig {
            algorithm: SignerAlgorithm::Ed25519,
            signing_field: "private_key".to_string(),
            key_field: Some("api_key".to_string()),
            key_placement: Some(SignerValuePlacement::Header),
            key_name: Some("X-MBX-APIKEY".to_string()),
            signature_param: "signature".to_string(),
            signature_encoding: SignatureEncoding::Base64,
            timestamp_param: None,
            timestamp_unit: None,
            canonicalization: QueryCanonicalization {
                mode: QueryCanonicalizationMode::SortByKey,
            },
        }));

        let url = apply_profile_auth_to_url(
            "https://api.binance.com/api/v3/account?recvWindow=5000&symbol=BTCUSDT",
            &profile,
        )
        .unwrap();
        let parsed = url::Url::parse(&url).unwrap();
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        let canonical = canonicalize_pairs(
            &pairs
                .iter()
                .filter(|(name, _)| name != "signature")
                .cloned()
                .collect::<Vec<_>>(),
            &QueryCanonicalizationMode::SortByKey,
        );
        let expected = encode_signature(
            &ed25519_sign(
                TEST_ED25519_PRIVATE_KEY_PEM,
                encode_query_pairs(&canonical).as_bytes(),
            )
            .unwrap(),
            &SignatureEncoding::Base64,
        );
        let actual = pairs
            .iter()
            .find(|(name, _)| name == "signature")
            .map(|(_, value)| value.clone())
            .unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn validate_signer_config_rejects_ed25519_non_base64_encoding() {
        let err = validate_signer_config(&AuthSignerConfig::Ed25519QueryV1(
            Ed25519QuerySignerConfig {
                algorithm: SignerAlgorithm::Ed25519,
                signing_field: "private_key".to_string(),
                key_field: Some("api_key".to_string()),
                key_placement: Some(SignerValuePlacement::Header),
                key_name: Some("X-MBX-APIKEY".to_string()),
                signature_param: "signature".to_string(),
                signature_encoding: SignatureEncoding::Hex,
                timestamp_param: None,
                timestamp_unit: None,
                canonicalization: QueryCanonicalization::default(),
            },
        ))
        .unwrap_err();

        assert!(err.to_string().contains("signature_encoding=base64"));
    }

    #[test]
    fn validate_signer_config_rejects_jwt_bearer_zero_ttl() {
        let err = validate_signer_config(&AuthSignerConfig::JwtBearerV1(JwtBearerSignerConfig {
            algorithm: JwtSignerAlgorithm::Es256,
            private_key_field: "private_key".to_string(),
            header_typ: None,
            header_kid_field: None,
            expires_in_seconds: 0,
            claims: JwtBearerClaimsConfig::default(),
            request_claim: None,
        }))
        .unwrap_err();

        assert!(err.to_string().contains("expires_in_seconds > 0"));
    }

    #[test]
    fn validate_signer_config_rejects_duplicate_jwt_claim_names() {
        let err = validate_signer_config(&AuthSignerConfig::JwtBearerV1(JwtBearerSignerConfig {
            algorithm: JwtSignerAlgorithm::Es256,
            private_key_field: "private_key".to_string(),
            header_typ: None,
            header_kid_field: None,
            expires_in_seconds: 120,
            claims: JwtBearerClaimsConfig {
                static_claims: HashMap::from([("iss".to_string(), "cdp".to_string())]),
                from_fields: HashMap::from([("iss".to_string(), "key_id".to_string())]),
                time: HashMap::new(),
            },
            request_claim: None,
        }))
        .unwrap_err();

        assert!(err
            .to_string()
            .contains("defines claim 'iss' more than once"));
    }

    #[test]
    fn resolved_api_key_headers_skip_default_when_ed25519_signer_is_present() {
        let mut profile = Profile::new(String::new(), AuthType::ApiKey);
        profile.signer = Some(AuthSignerConfig::Ed25519QueryV1(Ed25519QuerySignerConfig {
            algorithm: SignerAlgorithm::Ed25519,
            signing_field: "private_key".to_string(),
            key_field: Some("api_key".to_string()),
            key_placement: Some(SignerValuePlacement::Header),
            key_name: Some("X-MBX-APIKEY".to_string()),
            signature_param: "signature".to_string(),
            signature_encoding: SignatureEncoding::Base64,
            timestamp_param: None,
            timestamp_unit: None,
            canonicalization: QueryCanonicalization::default(),
        }));

        assert!(profile.resolved_api_key_headers().unwrap().is_empty());
    }

    #[test]
    fn resolve_profile_request_auth_combines_query_and_headers() {
        let mut profile = Profile::new("token-123".to_string(), AuthType::ApiKey);
        profile.auth_headers = Some(vec![AuthHeader::new("X-Test-Key", "{{secret}}").unwrap()]);
        profile.auth_query_params =
            Some(vec![AuthQueryParam::new("api_key", "{{secret}}").unwrap()]);

        let resolved =
            resolve_profile_request_auth("https://example.com/ws?existing=1", &profile).unwrap();

        assert!(resolved.url.contains("existing=1"));
        assert!(resolved.url.contains("api_key=token-123"));
        assert_eq!(
            resolved.headers,
            vec![("X-Test-Key".to_string(), "token-123".to_string())]
        );
    }

    #[test]
    fn resolve_profile_request_auth_applies_path_prefix_before_query_params() {
        let mut profile = Profile::new("123:abc".to_string(), AuthType::ApiKey);
        profile.auth_query_params =
            Some(vec![AuthQueryParam::new("api_key", "{{secret}}").unwrap()]);
        profile.auth_path_prefix = Some("/bot{{secret}}".to_string());

        let resolved =
            resolve_profile_request_auth("https://api.telegram.org/getMe?existing=1", &profile)
                .unwrap();

        assert_eq!(
            resolved.url,
            "https://api.telegram.org/bot123:abc/getMe?existing=1&api_key=123%3Aabc"
        );
    }

    #[test]
    fn resolve_profile_request_auth_supports_oauth_query_token_without_default_header() {
        let mut profile = Profile::new("token-123".to_string(), AuthType::OAuth);
        profile.oauth = Some(OAuthProfile {
            access_token: Some("token-123".to_string()),
            ..Default::default()
        });
        profile.auth_query_params = Some(vec![AuthQueryParam::new("token", "{{secret}}").unwrap()]);

        let resolved =
            resolve_profile_request_auth("wss://streaming.bitquery.io/graphql", &profile).unwrap();

        assert_eq!(
            resolved.url,
            "wss://streaming.bitquery.io/graphql?token=token-123"
        );
        assert!(resolved.headers.is_empty());
    }

    #[test]
    fn resolve_profile_request_auth_supports_oauth_custom_headers() {
        let mut profile = Profile::new("token-123".to_string(), AuthType::OAuth);
        profile.oauth = Some(OAuthProfile {
            access_token: Some("token-123".to_string()),
            ..Default::default()
        });
        profile.auth_headers = Some(vec![AuthHeader::new("X-Token", "{{secret}}").unwrap()]);

        let resolved =
            resolve_profile_request_auth("https://example.com/graphql", &profile).unwrap();

        assert_eq!(resolved.url, "https://example.com/graphql");
        assert_eq!(
            resolved.headers,
            vec![("X-Token".to_string(), "token-123".to_string())]
        );
    }

    #[test]
    fn apply_profile_auth_to_url_does_not_apply_path_prefix() {
        let mut profile = Profile::new("123:abc".to_string(), AuthType::ApiKey);
        profile.auth_path_prefix = Some("/bot{{secret}}".to_string());

        let resolved =
            apply_profile_auth_to_url("https://api.telegram.org/openapi.json", &profile).unwrap();

        assert_eq!(resolved, "https://api.telegram.org/openapi.json");
    }

    #[test]
    fn resolve_profile_request_auth_includes_signer_header_and_signed_query() {
        let mut profile = Profile::new("unused".to_string(), AuthType::ApiKey);
        profile
            .set_field_source(
                "secret_key".to_string(),
                SecretSource::Literal {
                    value: "super-secret".to_string(),
                },
            )
            .unwrap();
        profile
            .set_field_source(
                "api_key".to_string(),
                SecretSource::Literal {
                    value: "key-123".to_string(),
                },
            )
            .unwrap();
        profile.signer = Some(AuthSignerConfig::HmacQueryV1(HmacQuerySignerConfig {
            algorithm: SignerAlgorithm::HmacSha256,
            signing_field: "secret_key".to_string(),
            key_field: Some("api_key".to_string()),
            key_placement: Some(SignerValuePlacement::Header),
            key_name: Some("X-MBX-APIKEY".to_string()),
            signature_param: "signature".to_string(),
            signature_encoding: SignatureEncoding::Hex,
            timestamp_param: None,
            timestamp_unit: None,
            canonicalization: QueryCanonicalization::default(),
        }));

        let resolved =
            resolve_profile_request_auth("https://api.binance.com/ws?symbol=BTCUSDT", &profile)
                .unwrap();

        assert!(resolved.url.contains("signature="));
        assert_eq!(
            resolved.headers,
            vec![("X-MBX-APIKEY".to_string(), "key-123".to_string())]
        );
    }

    #[test]
    fn resolve_profile_request_auth_with_context_includes_request_scoped_jwt_bearer() {
        let mut profile = Profile::new(String::new(), AuthType::ApiKey);
        profile
            .set_field_source(
                "private_key".to_string(),
                SecretSource::Literal {
                    value: TEST_ES256_PRIVATE_KEY_PEM.to_string(),
                },
            )
            .unwrap();
        profile
            .set_field_source(
                "key_id".to_string(),
                SecretSource::Literal {
                    value: "organizations/test/apiKeys/key-1".to_string(),
                },
            )
            .unwrap();
        profile.signer = Some(AuthSignerConfig::JwtBearerV1(JwtBearerSignerConfig {
            algorithm: JwtSignerAlgorithm::Es256,
            private_key_field: "private_key".to_string(),
            header_typ: Some("JWT".to_string()),
            header_kid_field: Some("key_id".to_string()),
            expires_in_seconds: 120,
            claims: JwtBearerClaimsConfig {
                static_claims: HashMap::from([("iss".to_string(), "cdp".to_string())]),
                from_fields: HashMap::from([("sub".to_string(), "key_id".to_string())]),
                time: HashMap::from([
                    ("nbf".to_string(), JwtTimeClaimValue::Now),
                    ("exp".to_string(), JwtTimeClaimValue::NowPlusTtl),
                ]),
            },
            request_claim: Some(JwtRequestClaimConfig {
                name: "uri".to_string(),
                format: JwtRequestClaimFormat::String,
                value_template: "{{request.method}} {{request.host}}{{request.path}}".to_string(),
            }),
        }));

        let resolved = resolve_profile_request_auth_with_context(
            &AuthRequestContext::new("post", "https://api.coinbase.com/api/v3/brokerage/accounts"),
            &profile,
        )
        .unwrap();

        assert_eq!(
            resolved.url,
            "https://api.coinbase.com/api/v3/brokerage/accounts"
        );
        let token = resolved
            .headers
            .iter()
            .find(|(name, _)| name == "authorization")
            .map(|(_, value)| value.strip_prefix("Bearer ").unwrap().to_string())
            .unwrap();
        let (header, claims) = decode_jwt(&token);
        assert_eq!(header["alg"], "ES256");
        assert_eq!(header["typ"], "JWT");
        assert_eq!(header["kid"], "organizations/test/apiKeys/key-1");
        assert_eq!(claims["iss"], "cdp");
        assert_eq!(claims["sub"], "organizations/test/apiKeys/key-1");
        assert_eq!(
            claims["uri"],
            "POST api.coinbase.com/api/v3/brokerage/accounts"
        );
        let nbf = claims["nbf"].as_u64().unwrap();
        let exp = claims["exp"].as_u64().unwrap();
        assert_eq!(exp - nbf, 120);
    }

    #[test]
    fn resolve_profile_request_auth_with_context_supports_array_request_claim() {
        let mut profile = Profile::new(String::new(), AuthType::ApiKey);
        profile
            .set_field_source(
                "private_key".to_string(),
                SecretSource::Literal {
                    value: TEST_ES256_PRIVATE_KEY_PEM.to_string(),
                },
            )
            .unwrap();
        profile.signer = Some(AuthSignerConfig::JwtBearerV1(JwtBearerSignerConfig {
            algorithm: JwtSignerAlgorithm::Es256,
            private_key_field: "private_key".to_string(),
            header_typ: None,
            header_kid_field: None,
            expires_in_seconds: 60,
            claims: JwtBearerClaimsConfig::default(),
            request_claim: Some(JwtRequestClaimConfig {
                name: "uris".to_string(),
                format: JwtRequestClaimFormat::SingleElementArray,
                value_template: "{{request.method}} {{request.host}}{{request.path}}".to_string(),
            }),
        }));

        let resolved = resolve_profile_request_auth_with_context(
            &AuthRequestContext::new("get", "https://api.coinbase.com/api/v3/brokerage/accounts"),
            &profile,
        )
        .unwrap();
        let token = resolved.headers[0].1.strip_prefix("Bearer ").unwrap();
        let (_, claims) = decode_jwt(token);
        assert_eq!(
            claims["uris"],
            JsonValue::Array(vec![JsonValue::String(
                "GET api.coinbase.com/api/v3/brokerage/accounts".to_string()
            )])
        );
    }

    #[test]
    fn resolve_profile_request_auth_with_context_supports_sec1_ec_private_key_pem() {
        let mut profile = Profile::new(String::new(), AuthType::ApiKey);
        profile
            .set_field_source(
                "private_key".to_string(),
                SecretSource::Literal {
                    value: TEST_ES256_PRIVATE_KEY_SEC1_PEM.to_string(),
                },
            )
            .unwrap();
        profile
            .set_field_source(
                "key_id".to_string(),
                SecretSource::Literal {
                    value: "organizations/test/apiKeys/key-1".to_string(),
                },
            )
            .unwrap();
        profile.signer = Some(AuthSignerConfig::JwtBearerV1(JwtBearerSignerConfig {
            algorithm: JwtSignerAlgorithm::Es256,
            private_key_field: "private_key".to_string(),
            header_typ: Some("JWT".to_string()),
            header_kid_field: Some("key_id".to_string()),
            expires_in_seconds: 120,
            claims: JwtBearerClaimsConfig {
                static_claims: HashMap::from([("iss".to_string(), "cdp".to_string())]),
                from_fields: HashMap::from([("sub".to_string(), "key_id".to_string())]),
                time: HashMap::from([
                    ("nbf".to_string(), JwtTimeClaimValue::Now),
                    ("exp".to_string(), JwtTimeClaimValue::NowPlusTtl),
                ]),
            },
            request_claim: Some(JwtRequestClaimConfig {
                name: "uri".to_string(),
                format: JwtRequestClaimFormat::String,
                value_template: "{{request.method}} {{request.host}}{{request.path}}".to_string(),
            }),
        }));

        let resolved = resolve_profile_request_auth_with_context(
            &AuthRequestContext::new("get", "https://api.coinbase.com/api/v3/brokerage/accounts"),
            &profile,
        )
        .unwrap();
        let token = resolved.headers[0].1.strip_prefix("Bearer ").unwrap();
        let (header, claims) = decode_jwt(token);
        assert_eq!(header["alg"], "ES256");
        assert_eq!(header["kid"], "organizations/test/apiKeys/key-1");
        assert_eq!(claims["iss"], "cdp");
        assert_eq!(claims["sub"], "organizations/test/apiKeys/key-1");
        assert_eq!(
            claims["uri"],
            "GET api.coinbase.com/api/v3/brokerage/accounts"
        );
    }

    #[test]
    fn auth_profile_to_metadata_rejects_jwt_bearer_signer() {
        let mut profile = Profile::new(String::new(), AuthType::ApiKey);
        profile.signer = Some(AuthSignerConfig::JwtBearerV1(JwtBearerSignerConfig {
            algorithm: JwtSignerAlgorithm::Es256,
            private_key_field: "private_key".to_string(),
            header_typ: None,
            header_kid_field: None,
            expires_in_seconds: 60,
            claims: JwtBearerClaimsConfig::default(),
            request_claim: None,
        }));

        let err = auth_profile_to_metadata(&profile).unwrap_err();
        assert!(err
            .to_string()
            .contains("jwt_bearer_v1 signer is only supported for HTTP-style requests"));
    }

    #[test]
    fn resolve_profile_request_auth_keeps_basic_auth_username_only_semantics() {
        use base64::Engine;

        let profile = Profile::new("alice".to_string(), AuthType::Basic);
        let resolved = resolve_profile_request_auth("https://example.com/ws", &profile).unwrap();

        assert_eq!(
            resolved.headers,
            vec![(
                "authorization".to_string(),
                format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode("alice:")
                )
            )]
        );
    }
}
