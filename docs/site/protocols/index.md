# Protocols

UXC presents multiple protocol families through one top-level CLI contract.

## Supported Protocols

- OpenAPI / Swagger
- [MCP over HTTP and stdio](./mcp.md)
- GraphQL introspection and execution
- gRPC reflection-based discovery and unary invocation
- JSON-RPC with OpenRPC-style discovery

## Operation Naming

- OpenAPI: `method:/path`
- gRPC: `Service/Method`
- GraphQL: `query/name` or `mutation/name`
- MCP: tool name
- JSON-RPC: method name

## Runtime Extensions

Related runtime support also includes:

- daemon-backed subscription lifecycle
- WebSocket-based subscription flows
- polling-based subscriptions
- provider-aware event intake for systems such as Slack, Discord, and Feishu

## Notes

UXC does not try to erase protocol differences completely.
It tries to make discovery, inspection, auth attachment, invocation, and output
feel consistent across them.

<!-- INDEX:START -->

- [Embedded Rust HTTP API client](./embedded-http.md)
  Rust hosts can use `uxc-client` for OpenAPI, GraphQL, and JSON-RPC discovery and invocation without embedding the CLI. The host can supply auth through `ClientAuth::Managed`, including a provider that refreshes credentials.
  <!-- mdorigin:index kind=article -->

- [Embedded Rust MCP client](./embedded-mcp.md)
  Rust applications can depend directly on `uxc-mcp` to use MCP in process on a Tokio runtime. This does not pull in the UXC CLI, daemon, SQLite, or gRPC. Streamable HTTP supports HTTPS via rustls without depending on the root `uxc` crate. Existing users of `uxc::mcp` can continue to use that API.
  <!-- mdorigin:index kind=article -->

- [MCP](./mcp.md)
  For an in-process Rust integration, see the [embedded MCP client](./embedded-mcp.md).
  <!-- mdorigin:index kind=article -->

<!-- INDEX:END -->
