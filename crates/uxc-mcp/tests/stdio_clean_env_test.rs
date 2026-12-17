#![cfg(unix)]

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;
use uxc_mcp::transport::{
    DefaultStdioProcessExecutor, LiteralStdioProcessExecutor, StdioProcessExecutor,
    StdioSpawnOptions,
};
use uxc_mcp::{
    McpClient, McpConnectOptions, McpEndpoint, McpTimeouts, StdioEnvMode, CLEAN_ENV_BASE_ALLOWLIST,
};

/// Serializes tests in this integration binary that mutate parent process env vars.
fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

struct EnvGuard {
    saved: Vec<(String, Option<OsString>)>,
}

impl EnvGuard {
    fn set(vars: &[(&str, &str)]) -> Self {
        let mut saved = Vec::with_capacity(vars.len());
        for &(key, value) in vars {
            saved.push((key.to_string(), std::env::var_os(key)));
            std::env::set_var(key, value);
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, original) in self.saved.iter().rev() {
            match original {
                Some(val) => std::env::set_var(key, val),
                None => std::env::remove_var(key),
            }
        }
    }
}

const POLLUTED_PARENT_VARS: &[(&str, &str)] = &[
    ("UXC_TEST_SENTINEL", "parent-sentinel-value"),
    ("GITHUB_TOKEN", "parent-github-token"),
    ("EMAIL_USERNAME", "parent-user@example.invalid"),
    ("EMAIL_PASSWORD", "parent-email-password"),
    ("SMTP_HOST", "smtp.parent.example.invalid"),
    ("SMTP_PORT", "587"),
    ("SMTP_USER", "parent-smtp-user"),
    ("SMTP_PASSWORD", "parent-smtp-pass"),
    ("JMAP_URL", "https://jmap.parent.example.invalid"),
    ("JMAP_TOKEN", "parent-jmap-token"),
    ("TMPDIR", "/tmp/uxc-uncontrolled-parent-tmpdir"),
];

const BASE_ALLOWLIST_ENSURED: &[(&str, &str)] = &[
    ("LOGNAME", "uxc-test-logname"),
    ("SHELL", "/bin/sh"),
    ("TERM", "xterm-256color"),
    ("USER", "uxc-test-user"),
];

/// Minimal MCP stdio server fixture (supports both modern `server/discover` and
/// legacy `initialize` modes) that returns `os.environ` from `tools/call(dump_env)`.
/// When `probe_log_path` is provided as argv[2], every spawned process appends
/// whether `UXC_TEST_SENTINEL` was visible to it, proving even the failed
/// `server/discover` probe in legacy fallback does not inherit parent env.
const ENV_DUMP_MCP_PY: &str = r#"
import json, os, sys

mode = sys.argv[1]
probe_log = sys.argv[2] if len(sys.argv) > 2 else ""

if probe_log:
    with open(probe_log, "a", encoding="utf-8") as fh:
        fh.write(json.dumps({
            "pid": os.getpid(),
            "has_sentinel": "UXC_TEST_SENTINEL" in os.environ,
            "has_smtp": "SMTP_HOST" in os.environ,
            "has_jmap": "JMAP_URL" in os.environ,
        }) + "\n")

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "server/discover":
        if mode == "modern":
            resp = {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "supportedVersions": ["2026-07-28"],
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "env-dump-modern", "version": "1.0.0"},
                },
            }
        else:
            resp = {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32601, "message": "Method not found"},
            }
    elif method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "env-dump-legacy", "version": "1.0.0"},
            },
        }
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [
                    {
                        "name": "dump_env",
                        "description": "Return child process environment",
                        "inputSchema": {"type": "object", "properties": {}},
                    }
                ]
            },
        }
    elif method == "tools/call":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "content": [{"type": "text", "text": json.dumps(dict(os.environ))}],
            },
        }
    else:
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {"code": -32601, "message": f"Unknown method {method}"},
        }
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;

async fn dump_child_env_via_client(
    mode: &str,
    probe_log: Option<&std::path::Path>,
    env_mode: StdioEnvMode,
    env_overrides: HashMap<String, String>,
) -> BTreeMap<String, String> {
    let mut args = vec![
        "-u".to_string(),
        "-c".to_string(),
        ENV_DUMP_MCP_PY.to_string(),
        mode.to_string(),
    ];
    if let Some(path) = probe_log {
        args.push(path.to_str().expect("UTF-8 probe log path").to_string());
    }
    let options = McpConnectOptions::new(McpEndpoint::Stdio {
        // Bare command name intentionally resolved through PATH (like `npx`).
        program: "python3".into(),
        args,
        env_overrides,
    })
    .with_timeouts(McpTimeouts {
        connect: Duration::from_secs(5),
        request: Duration::from_secs(5),
        close: Duration::from_secs(2),
    })
    .with_stdio_env(env_mode);

    let mut client = McpClient::connect(options).await.expect("connect mcp");
    let result = client
        .call_tool("dump_env", None)
        .await
        .expect("call dump_env");
    client.close().await.expect("close mcp");

    assert!(!result.is_error);
    let text = result.content[0]
        .get("text")
        .and_then(Value::as_str)
        .expect("text content");
    serde_json::from_str(text).expect("valid JSON env map")
}

async fn read_env_from_executor(
    executor: &dyn StdioProcessExecutor,
    options: &StdioSpawnOptions,
) -> BTreeMap<String, String> {
    // Bare `env` command resolved via PATH without shell-injected vars (`PWD`/`SHLVL`/`_`).
    let mut spawned = executor
        .spawn("env", &[], options)
        .await
        .expect("spawn env");
    let mut output = String::new();
    spawned
        .stdout
        .read_to_string(&mut output)
        .await
        .expect("read env stdout");
    let status = spawned.child.wait().await.expect("wait env");
    assert!(status.success(), "env exited with {status}");

    output
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[tokio::test]
async fn default_inherit_mode_preserves_existing_parent_env_and_override_behavior() {
    let _lock = env_lock().lock().await;
    let _guard = EnvGuard::set(POLLUTED_PARENT_VARS);

    let mut overrides = HashMap::new();
    overrides.insert("EMAIL_USERNAME".into(), "declared@example.test".into());
    overrides.insert("EXPLICIT_ONLY".into(), "explicit-val".into());

    let child_env =
        dump_child_env_via_client("modern", None, StdioEnvMode::default(), overrides).await;

    // Default mode inherits parent environment unchanged.
    assert_eq!(
        child_env.get("UXC_TEST_SENTINEL").map(String::as_str),
        Some("parent-sentinel-value")
    );
    assert_eq!(
        child_env.get("GITHUB_TOKEN").map(String::as_str),
        Some("parent-github-token")
    );
    assert_eq!(
        child_env.get("SMTP_HOST").map(String::as_str),
        Some("smtp.parent.example.invalid")
    );
    assert_eq!(
        child_env.get("JMAP_URL").map(String::as_str),
        Some("https://jmap.parent.example.invalid")
    );
    // Overrides still apply to child without mutating parent.
    assert_eq!(
        child_env.get("EMAIL_USERNAME").map(String::as_str),
        Some("declared@example.test")
    );
    assert_eq!(
        child_env.get("EXPLICIT_ONLY").map(String::as_str),
        Some("explicit-val")
    );
    assert_eq!(
        std::env::var("EMAIL_USERNAME").as_deref(),
        Ok("parent-user@example.invalid")
    );
}

#[tokio::test]
async fn clean_env_mode_blocks_parent_leaks_and_passes_allowlist_controlled_tmpdir_and_declared_mappings(
) {
    let _lock = env_lock().lock().await;
    let controlled_tmp = tempfile::tempdir().expect("controlled tmpdir");
    let controlled_tmp_str = controlled_tmp
        .path()
        .to_str()
        .expect("UTF-8 tmpdir")
        .to_string();

    let probe_dir = tempfile::tempdir().expect("probe log dir");
    let probe_log = probe_dir.path().join("probes.jsonl");

    let _allowlist_guard = EnvGuard::set(BASE_ALLOWLIST_ENSURED);
    let _polluted_guard = EnvGuard::set(POLLUTED_PARENT_VARS);

    // Test both modern (server/discover) and legacy (failed probe + initialize fallback) paths.
    for mode in ["modern", "legacy"] {
        let mut overrides = HashMap::new();
        overrides.insert("TMPDIR".into(), controlled_tmp_str.clone());
        overrides.insert("EMAIL_USERNAME".into(), "declared-user@example.test".into());
        overrides.insert("EMAIL_PASSWORD".into(), "declared-password".into());
        overrides.insert("IMAP_HOST".into(), "imap.declared.example.test".into());
        overrides.insert("IMAP_PORT".into(), "993".into());

        let child_env = dump_child_env_via_client(
            mode,
            (mode == "legacy").then_some(probe_log.as_path()),
            StdioEnvMode::Clean,
            overrides,
        )
        .await;

        // Parent sentinel, unmapped same-name credential, and fake SMTP/JMAP vars must not leak.
        for forbidden in [
            "UXC_TEST_SENTINEL",
            "GITHUB_TOKEN",
            "SMTP_HOST",
            "SMTP_PORT",
            "SMTP_USER",
            "SMTP_PASSWORD",
            "JMAP_URL",
            "JMAP_TOKEN",
        ] {
            assert!(
                !child_env.contains_key(forbidden),
                "mode={mode}: leaked parent var {forbidden}"
            );
        }

        // Declared mappings and controlled temp dir must arrive with exact caller values.
        assert_eq!(
            child_env.get("TMPDIR").map(String::as_str),
            Some(controlled_tmp_str.as_str())
        );
        assert_eq!(
            child_env.get("EMAIL_USERNAME").map(String::as_str),
            Some("declared-user@example.test")
        );
        assert_eq!(
            child_env.get("EMAIL_PASSWORD").map(String::as_str),
            Some("declared-password")
        );
        assert_eq!(
            child_env.get("IMAP_HOST").map(String::as_str),
            Some("imap.declared.example.test")
        );
        assert_eq!(child_env.get("IMAP_PORT").map(String::as_str), Some("993"));

        // Base allowlist variables present in parent must exist in child.
        for &allowed in CLEAN_ENV_BASE_ALLOWLIST {
            if let Ok(expected) = std::env::var(allowed) {
                assert_eq!(
                    child_env.get(allowed).map(String::as_str),
                    Some(expected.as_str()),
                    "mode={mode}: missing or altered base allowlist var {allowed}"
                );
            }
        }
    }

    // Legacy handshake spawns two child processes (failed server/discover probe + initialize).
    // Verify neither process saw polluted parent variables.
    let probe_lines: Vec<Value> = std::fs::read_to_string(&probe_log)
        .expect("read probe log")
        .lines()
        .map(|line| serde_json::from_str(line).expect("probe json"))
        .collect();
    assert_eq!(probe_lines.len(), 2, "expected probe + legacy spawn");
    for entry in probe_lines {
        assert_eq!(entry["has_sentinel"], Value::Bool(false));
        assert_eq!(entry["has_smtp"], Value::Bool(false));
        assert_eq!(entry["has_jmap"], Value::Bool(false));
    }

    // Parent process environment must remain untouched.
    assert_eq!(
        std::env::var("UXC_TEST_SENTINEL").as_deref(),
        Ok("parent-sentinel-value")
    );
    assert_eq!(
        std::env::var("EMAIL_USERNAME").as_deref(),
        Ok("parent-user@example.invalid")
    );
    assert_eq!(
        std::env::var("TMPDIR").as_deref(),
        Ok("/tmp/uxc-uncontrolled-parent-tmpdir")
    );
}

#[tokio::test]
async fn clean_env_mode_with_empty_overrides_passes_only_base_allowlist() {
    let _lock = env_lock().lock().await;
    let _allowlist_guard = EnvGuard::set(BASE_ALLOWLIST_ENSURED);
    let _polluted_guard = EnvGuard::set(POLLUTED_PARENT_VARS);

    let options = StdioSpawnOptions::default().with_env_mode(StdioEnvMode::Clean);
    let expected_keys: BTreeSet<String> = CLEAN_ENV_BASE_ALLOWLIST
        .iter()
        .filter(|&&key| std::env::var_os(key).is_some())
        .map(|&key| key.to_string())
        .collect();
    assert!(
        expected_keys.contains("PATH"),
        "PATH must be present for bare command execution"
    );

    // Verify both executors (embedded literal executor and CLI default executor) pass
    // strictly the base allowlist when env_overrides is empty.
    for executor in [
        &LiteralStdioProcessExecutor as &dyn StdioProcessExecutor,
        &DefaultStdioProcessExecutor as &dyn StdioProcessExecutor,
    ] {
        let child_env = read_env_from_executor(executor, &options).await;
        let actual_keys: BTreeSet<String> = child_env.keys().cloned().collect();
        assert_eq!(actual_keys, expected_keys);
        assert!(!child_env.contains_key("TMPDIR"));
        assert!(!child_env.contains_key("UXC_TEST_SENTINEL"));
        assert!(!child_env.contains_key("GITHUB_TOKEN"));
        assert!(!child_env.contains_key("SMTP_HOST"));
        assert!(!child_env.contains_key("JMAP_URL"));
    }

    // Also verify empty overrides over McpClient::connect succeeds and leaks nothing.
    let child_env =
        dump_child_env_via_client("modern", None, StdioEnvMode::Clean, HashMap::new()).await;
    for &(forbidden, _) in POLLUTED_PARENT_VARS {
        assert!(
            !child_env.contains_key(forbidden),
            "empty clean env leaked {forbidden}"
        );
    }
    for &allowed in CLEAN_ENV_BASE_ALLOWLIST {
        if let Ok(expected) = std::env::var(allowed) {
            assert_eq!(
                child_env.get(allowed).map(String::as_str),
                Some(expected.as_str())
            );
        }
    }
}
