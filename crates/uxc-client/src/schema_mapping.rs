//! Host-injectable OpenAPI schema URL mapping.
//!
//! The default resolver uses only pure in-memory builtin rules and never reads
//! `~/.uxc/schema_mappings.json` or environment files. Hosts (such as the UXC
//! CLI) may inject a custom resolver to layer user config rules on top.

use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappingSource {
    Builtin,
    UserConfig,
}

impl MappingSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Builtin => "builtin_mapping",
            Self::UserConfig => "user_mapping",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSchemaMapping {
    pub schema_url: String,
    pub source: MappingSource,
}

/// Resolves an OpenAPI schema URL when a service's runtime base URL and its
/// OpenAPI document URL differ.
pub trait SchemaMappingResolver: Send + Sync + std::fmt::Debug {
    fn resolve_openapi(&self, target_url: &str) -> Option<ResolvedSchemaMapping>;
}

/// Builtin-only resolver with zero filesystem or environment reads.
#[derive(Debug, Default)]
pub struct BuiltinSchemaMappingResolver;

impl SchemaMappingResolver for BuiltinSchemaMappingResolver {
    fn resolve_openapi(&self, target_url: &str) -> Option<ResolvedSchemaMapping> {
        let parsed = Url::parse(target_url).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        match host.as_str() {
            "api.github.com" => Some(ResolvedSchemaMapping {
                schema_url: "https://raw.githubusercontent.com/github/rest-api-description/main/descriptions/api.github.com/api.github.com.json".to_string(),
                source: MappingSource::Builtin,
            }),
            "api.telegram.org" => Some(ResolvedSchemaMapping {
                schema_url: "https://raw.githubusercontent.com/holon-run/uxc/main/skills/telegram-openapi-skill/references/telegram-bot.openapi.json".to_string(),
                source: MappingSource::Builtin,
            }),
            _ => None,
        }
    }
}

/// No-op resolver that disables implicit schema URL mappings.
#[derive(Debug, Default)]
pub struct NoopSchemaMappingResolver;

impl SchemaMappingResolver for NoopSchemaMappingResolver {
    fn resolve_openapi(&self, _target_url: &str) -> Option<ResolvedSchemaMapping> {
        None
    }
}
