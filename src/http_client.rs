//! HTTP client construction re-exported from the `uxc-mcp` kernel.

pub use uxc_mcp::http_client::build_resilient_http_client;

use reqwest::Client;
use std::time::Duration;

#[allow(dead_code)]
const DEFAULT_USER_AGENT: &str = concat!("uxc/", env!("CARGO_PKG_VERSION"));

#[allow(dead_code)]
pub fn default_http_client(usage: &str) -> Client {
    build_resilient_http_client(Duration::from_secs(30), usage).unwrap_or_else(|err| {
        tracing::warn!(
            "Falling back to direct reqwest client for {} after resilient build failure: {}",
            usage,
            err
        );
        Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(DEFAULT_USER_AGENT)
            .build()
            .expect("default HTTP client fallback should build")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_resilient_http_client_succeeds_normally() {
        let client = build_resilient_http_client(Duration::from_secs(5), "unit test");
        assert!(client.is_ok());
    }

    #[tokio::test]
    async fn build_resilient_http_client_sets_default_user_agent() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/user-agent")
            .match_header("user-agent", DEFAULT_USER_AGENT)
            .with_status(200)
            .create_async()
            .await;

        let client = build_resilient_http_client(Duration::from_secs(5), "user-agent test")
            .expect("client should be created");
        let response = client
            .get(format!("{}/user-agent", server.url()))
            .send()
            .await
            .expect("request should succeed");
        assert!(response.status().is_success());
    }
}
