#![cfg(unix)]

use std::fmt::{self, Write as _};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};
use uxc_mcp::stdio_client::McpStdioClient;
use uxc_mcp::{McpClient, McpConnectOptions, McpEndpoint, McpError, PollEventsParams};

const STDERR_LINES: [&str; 3] = [
    "token=fixture-only-5028-token",
    "https://example.invalid/poll?secret=fixture-only-5028-query",
    "Authorization: Bearer fixture-only-5028-auth",
];
const MARKERS: [&str; 3] = [
    "fixture-only-5028-token",
    "fixture-only-5028-query",
    "fixture-only-5028-auth",
];
const DRAIN_EVENT: &str = "MCP stdio child stderr drain finished";

const POLL_FIXTURE: &str = r#"
    IFS= read -r request || exit 1
    case "$request" in *'"method":"server/discover"'*) ;; *) exit 2 ;; esac
    printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"supportedVersions":["2026-07-28"],"capabilities":{"extensions":{"io.modelcontextprotocol/events":{}}}}}'
    IFS= read -r request || exit 1
    case "$request" in *'"method":"events/poll"'*) ;; *) exit 2 ;; esac
    printf '%s\n' "$@" >&2
    exec 2>&-
    printf '{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"synthetic poll failure: %s","data":["%s","%s"]}}\n' "$1" "$2" "$3"
    while IFS= read -r request; do :; done
"#;

struct Capture {
    level: Level,
    output: Arc<Mutex<String>>,
    drained: Arc<Notify>,
}

impl Subscriber for Capture {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() <= self.level
    }

    fn event(&self, event: &Event<'_>) {
        struct Fields(String);
        impl Visit for Fields {
            fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
                write!(self.0, "{}={value:?} ", field.name()).unwrap();
            }
        }

        let mut fields = Fields(String::new());
        event.record(&mut fields);
        writeln!(self.output.lock().unwrap(), "{}", fields.0).unwrap();
        if fields.0.contains(DRAIN_EVENT) {
            self.drained.notify_one();
        }
    }

    // This test collects events, not spans.
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

fn embedded_fixture(script: &str) -> McpConnectOptions {
    McpConnectOptions::new(McpEndpoint::Stdio {
        program: "/bin/sh".into(),
        args: ["-c", script, "stdio-fixture"]
            .into_iter()
            .chain(STDERR_LINES)
            .map(str::to_owned)
            .collect(),
        env_overrides: Default::default(),
    })
}

fn assert_no_stderr(output: &str) {
    for (line, marker) in STDERR_LINES.into_iter().zip(MARKERS) {
        assert!(!output.contains(line) && !output.contains(marker));
    }
}

// Keep the tracing subscriber scoped to the current thread running the spawned
// stderr reader as well as the connection under test.
#[tokio::test(flavor = "current_thread")]
async fn embedded_poll_failure_logs_only_stderr_metadata_at_debug_and_trace() {
    for level in [Level::DEBUG, Level::TRACE] {
        let output = Arc::new(Mutex::new(String::new()));
        let drained = Arc::new(Notify::new());
        let _subscriber = tracing::subscriber::set_default(Capture {
            level,
            output: output.clone(),
            drained: drained.clone(),
        });
        tracing::trace!("trace capture probe");

        let mut client = McpClient::connect(embedded_fixture(POLL_FIXTURE))
            .await
            .unwrap();
        let err = client
            .poll_events_once(PollEventsParams::new("fixture"))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            McpError::Protocol {
                json_rpc_code: Some(-32000),
                message: None
            }
        );
        assert!(err.to_string().contains("-32000"));
        assert_no_stderr(&err.to_string());
        tokio::time::timeout(Duration::from_secs(2), drained.notified())
            .await
            .expect("stderr drain event was not captured");
        client.close().await.unwrap();

        let log = output.lock().unwrap();
        assert_no_stderr(&log);
        let drain = log.lines().find(|line| line.contains(DRAIN_EVENT)).unwrap();
        assert!(drain.contains("lines_read=3"));
        assert!(drain.contains("reached_eof=true"));
        assert_eq!(log.contains("trace capture probe"), level == Level::TRACE);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn embedded_discovery_exit_does_not_log_stderr_and_cli_diagnostics_still_do() {
    let output = Arc::new(Mutex::new(String::new()));
    let _subscriber = tracing::subscriber::set_default(Capture {
        level: Level::DEBUG,
        output: output.clone(),
        drained: Arc::new(Notify::new()),
    });
    const EXIT_FIXTURE: &str = r#"printf '%s\n' "$@" >&2; exit 23"#;
    let err = McpClient::connect(embedded_fixture(EXIT_FIXTURE))
        .await
        .err()
        .expect("fixture exited before responding");
    assert_eq!(err, McpError::Disconnected);
    {
        let mut log = output.lock().unwrap();
        assert_no_stderr(&log);
        assert!(log.contains(DRAIN_EVENT));
        assert!(log.contains("exit code 23"));
        log.clear();
    }

    let args = ["-c", EXIT_FIXTURE, "stdio-fixture"]
        .into_iter()
        .chain(STDERR_LINES)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    // The CLI's existing constructors keep startup diagnostics and raw DEBUG
    // lines. Assert on the stderr event itself, not the spawn-argument log.
    let err = McpStdioClient::connect("/bin/sh", &args)
        .await
        .err()
        .expect("fixture exited before responding");
    let log = output.lock().unwrap();
    for line in STDERR_LINES {
        assert!(log
            .lines()
            .any(|entry| entry.contains("MCP stdio child stderr:") && entry.contains(line)));
        assert!(err.to_string().contains(line));
    }
}
