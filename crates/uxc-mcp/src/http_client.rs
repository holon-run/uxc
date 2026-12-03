//! Resilient HTTP client construction for the MCP kernel.

use anyhow::{Context, Result};
use reqwest::Client;
use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::Duration;

const DEFAULT_USER_AGENT: &str = concat!("uxc/", env!("CARGO_PKG_VERSION"));

fn build_client(timeout: Duration, disable_proxy: bool) -> Result<Client> {
    let mut builder = Client::builder()
        .timeout(timeout)
        .user_agent(DEFAULT_USER_AGENT);
    if disable_proxy {
        builder = builder.no_proxy();
    }
    builder.build().context("Failed to create HTTP client")
}

fn panic_message(payload: Box<dyn Any + Send>) -> String {
    let payload_ref = &*payload;
    if let Some(msg) = payload_ref.downcast_ref::<&str>() {
        (*msg).to_string()
    } else if let Some(msg) = payload_ref.downcast_ref::<String>() {
        msg.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

/// Build a reqwest client, falling back to `no_proxy()` if the primary build
/// panics (for example when the system proxy configuration is malformed).
pub fn build_resilient_http_client(timeout: Duration, usage: &str) -> Result<Client> {
    let primary = catch_unwind(AssertUnwindSafe(|| build_client(timeout, false)));
    match primary {
        Ok(Ok(client)) => Ok(client),
        Ok(Err(err)) => Err(err).with_context(|| {
            format!(
                "Failed to create HTTP client for {} (default proxy configuration)",
                usage
            )
        }),
        Err(payload) => {
            let message = panic_message(payload);
            tracing::warn!(
                "Reqwest client creation panicked for {}. Retrying with no_proxy(). panic={}",
                usage,
                message
            );
            build_client(timeout, true).with_context(|| {
                format!(
                    "Failed to create HTTP client for {} using no_proxy fallback",
                    usage
                )
            })
        }
    }
}
