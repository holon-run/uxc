//! In-process stdio fake server for transport and event-stream tests.

use crate::mcp::{McpClient, McpTimeouts};
use crate::stdio_client::McpStdioClient;
use crate::transport::{LiteralStdioProcessExecutor, McpStdioTransport, StderrDiagnostics};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

/// What the test asks the server side to write, or whether to hang up.
enum ServerMessage {
    Line(String),
    Disconnect,
}

/// A scriptable MCP server connected to a client through in-memory pipes.
///
/// The transport runs its usual reader and writer tasks; only the child
/// process is a stand-in that is never spoken to. The test drives the
/// server side: it reads every request the client sends and writes
/// responses and notifications line by line, in a chosen order. It answers
/// `server/discover` itself with a modern server that advertises tools and
/// the Events extension.
pub(crate) struct FakeStdioServer {
    lines: mpsc::UnboundedSender<ServerMessage>,
    requests: tokio::sync::Mutex<mpsc::UnboundedReceiver<Value>>,
}

impl FakeStdioServer {
    /// Connect a client whose stdio transport reads and writes in-memory
    /// pipes served by a returned fake server.
    pub(crate) async fn connect(timeouts: McpTimeouts) -> Result<(McpClient, Self)> {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (lines_tx, lines_rx) = mpsc::unbounded_channel::<ServerMessage>();
        let (requests_tx, requests_rx) = mpsc::unbounded_channel::<Value>();
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let reader_lines = lines_tx.clone();
        tokio::spawn(read_client(server_reader, reader_lines, requests_tx));
        tokio::spawn(write_client(server_writer, lines_rx));

        // The transport only needs a child to wait for and kill.
        let child = tokio::process::Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .context("failed to spawn the stand-in child")?;
        let (reader, writer) = tokio::io::split(client_io);
        let transport = McpStdioTransport::with_streams(
            child,
            Box::new(writer),
            Box::new(reader),
            Box::new(tokio::io::empty()),
            Arc::new(LiteralStdioProcessExecutor),
            StderrDiagnostics::MetadataOnly,
        );
        let client = McpStdioClient::modern_over_transport(transport, timeouts.request).await?;
        Ok((
            McpClient::from_stdio_for_test(client, timeouts),
            Self {
                lines: lines_tx,
                requests: tokio::sync::Mutex::new(requests_rx),
            },
        ))
    }

    /// Write one raw line to the client.
    pub(crate) fn send(&self, line: impl Into<String>) {
        self.lines
            .send(ServerMessage::Line(line.into()))
            .expect("fake server writer exited");
    }

    /// Send `notifications/events/active` for a subscription.
    pub(crate) fn active(&self, subscription: i64) {
        self.notify(subscription, "notifications/events/active", json!({}));
    }

    /// Send one event occurrence for a subscription.
    pub(crate) fn event(&self, subscription: i64, event_id: &str) {
        self.notify(
            subscription,
            "notifications/events/event",
            json!({"eventId": event_id, "name": "reading", "data": {"id": event_id}}),
        );
    }

    /// Send `notifications/events/heartbeat` for a subscription.
    pub(crate) fn heartbeat(&self, subscription: i64, cursor: &str) {
        self.notify(
            subscription,
            "notifications/events/heartbeat",
            json!({"cursor": cursor}),
        );
    }

    /// Send a `notifications/events/*` message whose params are `params`
    /// plus the subscription id under `_meta`.
    pub(crate) fn notify(&self, subscription: i64, method: &str, mut params: Value) {
        params["_meta"] = json!({"io.modelcontextprotocol/subscriptionId": subscription});
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string());
    }

    /// Send a successful final response for a request.
    pub(crate) fn respond(&self, id: i64, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string());
    }

    /// Send an error response for a request.
    pub(crate) fn respond_error(&self, id: i64, code: i64, message: &str) {
        self.send(
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
                .to_string(),
        );
    }

    /// Wait for the next request or notification the client sent.
    pub(crate) async fn next_request(&self) -> Value {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            self.requests
                .lock()
                .await
                .recv()
                .await
                .expect("fake server reader exited")
        })
        .await
        .expect("the client sent no further request")
    }

    /// Close the server end of the pipe. The client reader observes EOF,
    /// as it would when a server process exits.
    pub(crate) fn disconnect(&self) {
        let _ = self.lines.send(ServerMessage::Disconnect);
    }
}

/// Forward everything the client writes to the test, answering
/// `server/discover` through the writer task.
async fn read_client(
    reader: tokio::io::ReadHalf<tokio::io::DuplexStream>,
    lines: mpsc::UnboundedSender<ServerMessage>,
    requests: mpsc::UnboundedSender<Value>,
) {
    let mut lines_from_client = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines_from_client.next_line().await {
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value["method"] == "server/discover" {
            let reply = json!({
                "jsonrpc": "2.0",
                "id": value["id"],
                "result": {
                    "supportedVersions": ["2026-07-28"],
                    "capabilities": {
                        "tools": {},
                        "extensions": {"io.modelcontextprotocol/events": {}}
                    },
                    "serverInfo": {"name": "fake-stdio", "version": "1"}
                }
            });
            let _ = lines.send(ServerMessage::Line(reply.to_string()));
        } else {
            let _ = requests.send(value);
        }
    }
    // The client closed its end; nothing more can be answered.
    let _ = lines.send(ServerMessage::Disconnect);
}

/// Write queued messages to the client until the test hangs up.
async fn write_client(
    mut writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    mut lines: mpsc::UnboundedReceiver<ServerMessage>,
) {
    while let Some(message) = lines.recv().await {
        let ServerMessage::Line(line) = message else {
            break;
        };
        if writer.write_all(line.as_bytes()).await.is_err()
            || writer.write_all(b"\n").await.is_err()
        {
            break;
        }
    }
    // The halves are borrowed, so dropping the writer alone would keep the
    // pipe open: shut the write half down to give the client reader EOF, as
    // it sees when the server process exits. The read half stays open.
    let _ = writer.shutdown().await;
}
