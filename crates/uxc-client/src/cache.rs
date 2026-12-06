//! In-memory and host-injectable schema caching for protocol adapters.
//!
//! Never reads or writes `~/.uxc/` or any disk path by default.

use anyhow::Result;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::RwLock;

/// Result of a schema cache lookup.
#[derive(Debug, Clone)]
pub enum SchemaCacheResult {
    Hit(Value),
    Miss,
    Bypassed,
}

/// Minimal schema cache interface consumed by protocol adapters.
pub trait SchemaCache: Send + Sync {
    fn get(&self, key: &str) -> Result<SchemaCacheResult>;
    fn put(&self, key: &str, schema: &Value) -> Result<()>;
}

/// Pure in-memory schema cache used by [`crate::UxcClient`] so repeated
/// `discover` / `list_operations` / `describe_operation` / `invoke` calls
/// fetch the upstream schema at most once per client instance.
#[derive(Debug, Default)]
pub struct InMemorySchemaCache {
    entries: RwLock<HashMap<String, Value>>,
}

impl InMemorySchemaCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.entries.write() {
            guard.clear();
        }
    }
}

impl SchemaCache for InMemorySchemaCache {
    fn get(&self, key: &str) -> Result<SchemaCacheResult> {
        let guard = self
            .entries
            .read()
            .map_err(|_| anyhow::anyhow!("in-memory schema cache poisoned"))?;
        match guard.get(key) {
            Some(val) => Ok(SchemaCacheResult::Hit(val.clone())),
            None => Ok(SchemaCacheResult::Miss),
        }
    }

    fn put(&self, key: &str, schema: &Value) -> Result<()> {
        let mut guard = self
            .entries
            .write()
            .map_err(|_| anyhow::anyhow!("in-memory schema cache poisoned"))?;
        guard.insert(key.to_string(), schema.clone());
        Ok(())
    }
}
