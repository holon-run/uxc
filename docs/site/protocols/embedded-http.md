# Embedded Rust HTTP API client

Rust hosts can use `uxc-client` for OpenAPI, GraphQL, and JSON-RPC discovery
and invocation without embedding the CLI. The host can supply auth through
`ClientAuth::Managed`, including a provider that refreshes credentials.

## Bind requests to an approved origin

If the host manages credentials for a service, use
`UxcClient::new_with_allowed_origin` with the origin approved in the service's
installation record. Obtain that origin from the host, not from a fetched API
description.

```rust
use uxc_client::{
    ClientAuth, ClientError, ClientProtocol, ManagedCredentials, UxcClient, UxcClientOptions,
};

fn connect(credentials: ManagedCredentials) -> Result<UxcClient, ClientError> {
    let options = UxcClientOptions::new(ClientProtocol::OpenApi, "https://api.example.com/v1")
        .with_auth(ClientAuth::Managed(credentials));
    UxcClient::new_with_allowed_origin(options, "https://api.example.com")
}
```

The client checks the final request URL against the approved scheme, host, and
effective port before each remote schema request, operation, and `401` retry.
For example, `https://api.example.com:443` matches `https://api.example.com`, but
`http://api.example.com` does not. Local OpenAPI and OpenRPC schema files still
work; their contents cannot authorize a different network origin. If a
service publishes its schema on a separate origin, the host can fetch and
validate it independently and supply a local file.

In this mode, the client rejects redirects even on the approved origin, does
not use system proxies, and does not allow an explicit `Host` header. Policy
rejections during discovery and invocation are returned as `ClientError::Upstream`;
redirect errors include the HTTP status but omit the `Location` and body. Pass
the final endpoint URL rather than relying on a redirect.

This is a URL-origin check, not an IP allowlist, DNS policy, or path-level
authorization check. Use HTTPS for credentialed services and enforce any
additional network restrictions in the host environment.

`UxcClient::new` and the CLI retain their existing HTTP behavior.
