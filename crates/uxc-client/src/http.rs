//! The send boundary shared by all schema HTTP adapters.

use anyhow::Result;
use reqwest::{header::HOST, Client, RequestBuilder, Response, StatusCode};
use std::time::Duration;
use url::{Origin, Url};
use uxc_mcp::http_client::build_resilient_http_client;

#[derive(Debug, thiserror::Error)]
pub(crate) enum OutboundRejection {
    #[error("request URL is outside the approved HTTP origin")]
    Origin,
    #[error("overriding the Host header is not allowed in origin-bound mode")]
    HostOverride,
    #[error("HTTP redirect blocked in origin-bound mode")]
    Redirect(StatusCode),
}

impl OutboundRejection {
    pub(crate) fn status(&self) -> Option<u16> {
        match self {
            Self::Redirect(status) => Some(status.as_u16()),
            _ => None,
        }
    }

    pub(crate) fn find(err: &anyhow::Error) -> Option<&Self> {
        err.chain().find_map(|cause| cause.downcast_ref::<Self>())
    }
}

pub(crate) struct HttpTransport {
    client: Client,
    allowed_origin: Option<Origin>,
}

impl HttpTransport {
    pub(crate) fn legacy(usage: &str) -> Self {
        let client = build_resilient_http_client(Duration::from_secs(30), usage)
            .unwrap_or_else(|_| Client::new());
        Self {
            client,
            allowed_origin: None,
        }
    }

    pub(crate) fn origin_bound(allowed_origin: Origin) -> reqwest::Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("uxc/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()?;
        Ok(Self {
            client,
            allowed_origin: Some(allowed_origin),
        })
    }

    pub(crate) fn client(&self) -> &Client {
        &self.client
    }

    pub(crate) async fn send(&self, builder: RequestBuilder) -> Result<Response> {
        let Some(allowed) = &self.allowed_origin else {
            return Ok(builder.send().await?);
        };

        // Check the final URL after schema resolution, authentication, and
        // serialization. Initial sends and both auth retry paths come here.
        let request = builder.build().map_err(reqwest::Error::without_url)?;
        if !matches_origin(request.url(), allowed) {
            return Err(OutboundRejection::Origin.into());
        }
        if request.headers().contains_key(HOST) {
            return Err(OutboundRejection::HostOverride.into());
        }

        let response = self
            .client
            .execute(request)
            .await
            .map_err(reqwest::Error::without_url)?;
        let status = response.status();
        if status.is_redirection() && status != StatusCode::NOT_MODIFIED {
            return Err(OutboundRejection::Redirect(status).into());
        }
        Ok(response)
    }
}

pub(crate) fn matches_origin(url: &Url, origin: &Origin) -> bool {
    // URL origin alone is insufficient: e.g. a blob URL may have an HTTP(S) origin.
    matches!(url.scheme(), "http" | "https") && &url.origin() == origin
}
