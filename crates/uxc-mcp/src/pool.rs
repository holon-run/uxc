//! Dependency-light in-memory MCP session pool for `stdio` and Streamable HTTP.
//!
//! Provides single-flight cold connection deduplication, idle TTL reaping,
//! exclusive resource key eviction (e.g., browser profile locks), optional
//! `tools/list` caching with `notifications/tools/list_changed` invalidation,
//! crash eviction with pre-send reconnection, and deterministic `evict` /
//! `shutdown` cleanup.
//!
//! Intentionally carries zero SQLite, daemon IPC, CLI, or `~/.uxc/` filesystem
//! dependencies. Trust boundaries, agent/tenant isolation, and credential
//! provenance belong to the embedding host via opaque `session_key` values.

use crate::mcp::{
    ListEventsParams, ListEventsResult, McpCallToolResult, McpClient, McpConnectOptions,
    McpDiscovery, McpError, McpTool,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

/// Default idle TTL for pooled sessions (5 minutes).
pub const DEFAULT_IDLE_TTL_SECS: u64 = 300;

/// Per-session pooling policy chosen by the embedding host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpSessionPolicy {
    /// Idle expiration duration. `None` or `Duration::ZERO` disables idle reaping.
    pub idle_ttl: Option<Duration>,
    /// Optional exclusive resource keys owned by this session while alive.
    /// Connecting a different `session_key` claiming any overlapping exclusive key
    /// evicts the prior owner first.
    pub exclusive_keys: Vec<String>,
    /// Whether to cache `tools/list` results in the pooled session (invalidated
    /// automatically when `notifications/tools/list_changed` is observed).
    pub cache_tools: bool,
}

impl Default for McpSessionPolicy {
    fn default() -> Self {
        Self {
            idle_ttl: Some(Duration::from_secs(DEFAULT_IDLE_TTL_SECS)),
            exclusive_keys: Vec::new(),
            cache_tools: true,
        }
    }
}

impl McpSessionPolicy {
    /// Convenience constructor with an explicit idle TTL in seconds (`0` disables idle reaping).
    pub fn with_idle_ttl_secs(idle_ttl_secs: u64) -> Self {
        Self {
            idle_ttl: (idle_ttl_secs > 0).then(|| Duration::from_secs(idle_ttl_secs)),
            ..Self::default()
        }
    }

    fn normalized_idle_ttl(&self) -> Option<Duration> {
        self.idle_ttl.filter(|ttl| !ttl.is_zero())
    }

    fn normalized_exclusive_keys(&self) -> Vec<String> {
        let mut keys = BTreeSet::new();
        for key in &self.exclusive_keys {
            let trimmed = key.trim();
            if !trimmed.is_empty() {
                keys.insert(trimmed.to_string());
            }
        }
        keys.into_iter().collect()
    }
}

/// Secret-free diagnostic snapshot of one pooled MCP session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpSessionSnapshot {
    pub session_key: String,
    pub transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_pid: Option<u32>,
    pub idle_ttl_secs: u64,
    pub idle_for_secs: u64,
    pub in_flight: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclusive_keys: Vec<String>,
    pub reuse_count: u64,
}

struct SessionMeta {
    transport: &'static str,
    child_pid: Option<u32>,
    last_used: Instant,
    idle_ttl: Option<Duration>,
    exclusive_keys: Vec<String>,
    reuse_count: u64,
    cache_tools: bool,
    cached_tools: Option<Vec<McpTool>>,
}

struct PooledSession {
    client: AsyncMutex<Option<McpClient>>,
    meta: StdMutex<SessionMeta>,
}

impl PooledSession {
    fn new(client: McpClient, policy: &McpSessionPolicy) -> Self {
        let transport = client.transport_kind();
        let child_pid = client.child_id();
        Self {
            client: AsyncMutex::new(Some(client)),
            meta: StdMutex::new(SessionMeta {
                transport,
                child_pid,
                last_used: Instant::now(),
                idle_ttl: policy.normalized_idle_ttl(),
                exclusive_keys: policy.normalized_exclusive_keys(),
                reuse_count: 0,
                cache_tools: policy.cache_tools,
                cached_tools: None,
            }),
        }
    }

    fn is_idle_expired(&self, now: Instant) -> bool {
        let meta = self.meta.lock().unwrap();
        meta.idle_ttl
            .is_some_and(|ttl| now.saturating_duration_since(meta.last_used) >= ttl)
    }

    fn update_policy_on_reuse(&self, policy: &McpSessionPolicy) {
        let mut meta = self.meta.lock().unwrap();
        meta.idle_ttl = policy.normalized_idle_ttl();
        meta.cache_tools = policy.cache_tools;
        if !policy.cache_tools {
            meta.cached_tools = None;
        }
    }

    fn snapshot(&self, session_key: &str, now: Instant) -> McpSessionSnapshot {
        let in_flight = self.client.try_lock().is_err();
        let meta = self.meta.lock().unwrap();
        McpSessionSnapshot {
            session_key: session_key.to_string(),
            transport: meta.transport.to_string(),
            child_pid: meta.child_pid,
            idle_ttl_secs: meta.idle_ttl.map(|d| d.as_secs()).unwrap_or(0),
            idle_for_secs: now.saturating_duration_since(meta.last_used).as_secs(),
            in_flight,
            exclusive_keys: meta.exclusive_keys.clone(),
            reuse_count: meta.reuse_count,
        }
    }
}

struct McpSessionPoolInner {
    sessions: AsyncMutex<HashMap<String, Arc<PooledSession>>>,
    init_locks: AsyncMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    exclusive_owners: AsyncMutex<HashMap<String, String>>,
    shutdown: AtomicBool,
    shutdown_notify: Notify,
}

/// Dependency-light in-memory MCP session pool shared by embedding hosts.
#[derive(Clone)]
pub struct McpSessionPool {
    inner: Arc<McpSessionPoolInner>,
}

impl Default for McpSessionPool {
    fn default() -> Self {
        Self::new()
    }
}

impl McpSessionPool {
    /// Create an empty session pool without spawning background tasks.
    /// Call [`Self::start_idle_reaper`] to enable periodic idle reaping or
    /// invoke [`Self::reap_idle`] explicitly.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(McpSessionPoolInner {
                sessions: AsyncMutex::new(HashMap::new()),
                init_locks: AsyncMutex::new(HashMap::new()),
                exclusive_owners: AsyncMutex::new(HashMap::new()),
                shutdown: AtomicBool::new(false),
                shutdown_notify: Notify::new(),
            }),
        }
    }

    /// Spawn a background task that periodically calls [`Self::reap_idle`] until
    /// [`Self::shutdown`] is invoked.
    pub fn start_idle_reaper(&self, interval: Duration) -> JoinHandle<()> {
        let pool = self.clone();
        let cadence = interval.max(Duration::from_millis(50));
        tokio::spawn(async move {
            loop {
                if pool.inner.shutdown.load(Ordering::Acquire) {
                    break;
                }
                tokio::select! {
                    _ = pool.inner.shutdown_notify.notified() => break,
                    _ = tokio::time::sleep(cadence) => {
                        if pool.inner.shutdown.load(Ordering::Acquire) {
                            break;
                        }
                        let reaped = pool.reap_idle().await;
                        if reaped > 0 {
                            debug!(reaped, "reaped idle/unusable MCP pooled sessions");
                        }
                    }
                }
            }
        })
    }

    /// Return the discovery snapshot for a pooled session, connecting if needed.
    pub async fn discover(
        &self,
        session_key: &str,
        options: McpConnectOptions,
        policy: McpSessionPolicy,
    ) -> Result<McpDiscovery, McpError> {
        let session = self.get_or_connect(session_key, options, &policy).await?;
        let mut guard = session.client.lock().await;
        let Some(client) = guard.as_mut() else {
            return Err(McpError::Disconnected);
        };
        if !client.is_usable() {
            let dead = guard.take();
            drop(guard);
            self.remove_if_same(session_key, &session).await;
            close_best_effort(session_key, dead).await;
            return Err(McpError::Disconnected);
        }
        let result = client.discover().await;
        touch_session(&session);
        result
    }

    /// List tools through a pooled session, honoring `policy.cache_tools` and
    /// `notifications/tools/list_changed` invalidation.
    ///
    /// If a previously pooled session died before the request is sent (e.g.,
    /// stdio subprocess crashed while idle), it is evicted and reconnected once
    /// transparently before calling `tools/list`.
    pub async fn list_tools(
        &self,
        session_key: &str,
        options: McpConnectOptions,
        policy: McpSessionPolicy,
    ) -> Result<Vec<McpTool>, McpError> {
        let cache_tools = policy.cache_tools;
        self.with_usable_session(session_key, options, &policy, async |session, client| {
            if cache_tools {
                let cached = session.meta.lock().unwrap().cached_tools.clone();
                if let Some(tools) = cached {
                    touch_session(session);
                    return Ok(tools);
                }
            }

            let result = client.list_tools().await;
            if let Ok(tools) = &result {
                if client.is_usable() {
                    let mut meta = session.meta.lock().unwrap();
                    meta.last_used = Instant::now();
                    meta.reuse_count = meta.reuse_count.saturating_add(1);
                    if meta.cache_tools {
                        meta.cached_tools = Some(tools.clone());
                    }
                }
            }
            result
        })
        .await
    }

    /// Fetch one `events/list` page using the pooled session.
    ///
    /// Events are never cached, regardless of [`McpSessionPolicy::cache_tools`].
    /// As with [`Self::list_tools`], connection setup is single-flight, uses
    /// the pool's exclusive keys, and replaces an unusable pooled connection
    /// once before the request. The pool does not retry request failures.
    pub async fn list_events_page(
        &self,
        session_key: &str,
        options: McpConnectOptions,
        policy: McpSessionPolicy,
        params: ListEventsParams,
    ) -> Result<ListEventsResult, McpError> {
        self.with_usable_session(
            session_key,
            options,
            &policy,
            async move |session, client| {
                let page = client.list_events_page(params).await?;
                if client.is_usable() {
                    touch_session(session);
                }
                Ok(page)
            },
        )
        .await
    }

    /// Enumerate the uncached event catalog from the beginning, requesting up
    /// to `max_pages` pages of `events/list`.
    ///
    /// Descriptors are returned in server order. A `None` [`ListEventsResult::next_cursor`]
    /// means the server reported the end of the catalog, including on the last
    /// allowed page. `Some(cursor)` means the limit was reached with more pages
    /// available; the result is incomplete.
    ///
    /// Holds the same pooled session for the entire walk. As with
    /// [`Self::list_events_page`], a stale pooled session can be replaced
    /// before the walk starts. A page error aborts the walk without returning
    /// partial results, reconnecting mid-walk, or retrying any request. A
    /// successful walk on a live session counts as one use, even if capped.
    pub async fn list_events(
        &self,
        session_key: &str,
        options: McpConnectOptions,
        policy: McpSessionPolicy,
        max_pages: NonZeroUsize,
    ) -> Result<ListEventsResult, McpError> {
        self.with_usable_session(session_key, options, &policy, async |session, client| {
            let mut events = Vec::new();
            let mut next_cursor = None;
            for _ in 0..max_pages.get() {
                let page = client
                    .list_events_page(ListEventsParams {
                        cursor: next_cursor,
                    })
                    .await?;
                events.extend(page.events);
                next_cursor = page.next_cursor;
                if next_cursor.is_none() {
                    break;
                }
            }
            if client.is_usable() {
                touch_session(session);
            }
            Ok(ListEventsResult {
                events,
                next_cursor,
            })
        })
        .await
    }

    /// Invoke one tool through a pooled session.
    ///
    /// If a previously cached session died while idle (detected *before* sending
    /// any RPC), it is evicted and reconnected once transparently. The pool
    /// does not replay transmitted requests; managed HTTP auth can replay
    /// once on a 401 within the same [`McpClient`] request.
    pub async fn call_tool(
        &self,
        session_key: &str,
        options: McpConnectOptions,
        policy: McpSessionPolicy,
        name: &str,
        arguments: Option<Value>,
    ) -> Result<McpCallToolResult, McpError> {
        self.with_usable_session(
            session_key,
            options,
            &policy,
            async move |session, client| {
                let result = client.call_tool(name, arguments).await;
                if client.is_usable() {
                    touch_session(session);
                }
                result
            },
        )
        .await
    }

    /// Run one operation with the per-session lock held. Only acquisition of a
    /// usable client can be retried; the operation itself is invoked once.
    async fn with_usable_session<T>(
        &self,
        session_key: &str,
        options: McpConnectOptions,
        policy: &McpSessionPolicy,
        operation: impl AsyncFnOnce(&PooledSession, &mut McpClient) -> Result<T, McpError>,
    ) -> Result<T, McpError> {
        let mut connect_options = Some(options);
        for attempt in 0..2 {
            let session = match self.lookup(session_key).await {
                Some(existing) => {
                    existing.update_policy_on_reuse(policy);
                    existing
                }
                None => {
                    let opts = connect_options.take().ok_or(McpError::Disconnected)?;
                    self.get_or_connect(session_key, opts, policy).await?
                }
            };

            let mut guard = session.client.lock().await;
            let usable = guard.as_mut().is_some_and(McpClient::is_usable);
            if !usable {
                let dead = guard.take();
                drop(guard);
                self.remove_if_same(session_key, &session).await;
                close_best_effort(session_key, dead).await;
                if attempt == 0 && connect_options.is_some() {
                    continue;
                }
                return Err(McpError::Disconnected);
            }

            let client = guard.as_mut().unwrap();
            if client.drain_tools_list_changed().await {
                session.meta.lock().unwrap().cached_tools = None;
            }
            let result = operation(&session, client).await;
            if !client.is_usable() {
                let dead = guard.take();
                drop(guard);
                self.remove_if_same(session_key, &session).await;
                close_best_effort(session_key, dead).await;
            }
            return result;
        }
        Err(McpError::Disconnected)
    }

    /// Evict and close one pooled session by exact `session_key`.
    /// Returns `true` if a session was removed.
    pub async fn evict(&self, session_key: &str) -> bool {
        let removed = {
            let mut sessions = self.inner.sessions.lock().await;
            sessions.remove(session_key)
        };
        self.clear_exclusive_keys_for(session_key).await;
        if let Some(session) = removed {
            let client = session.client.lock().await.take();
            close_best_effort(session_key, client).await;
            true
        } else {
            false
        }
    }

    /// Evict and close every pooled session whose `session_key` satisfies `predicate`.
    /// Returns the number of evicted sessions.
    pub async fn evict_matching<F>(&self, predicate: F) -> usize
    where
        F: Fn(&str) -> bool,
    {
        let matched: Vec<(String, Arc<PooledSession>)> = {
            let mut sessions = self.inner.sessions.lock().await;
            let keys: Vec<String> = sessions
                .keys()
                .filter(|k| predicate(k.as_str()))
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|k| sessions.remove(&k).map(|s| (k, s)))
                .collect()
        };
        let count = matched.len();
        for (key, session) in matched {
            self.clear_exclusive_keys_for(&key).await;
            let client = session.client.lock().await.take();
            close_best_effort(&key, client).await;
        }
        count
    }

    /// Scan cached sessions without blocking active in-flight calls, reaping
    /// expired (`idle_ttl`) or dead (`!is_usable()`) sessions and stale init locks.
    pub async fn reap_idle(&self) -> usize {
        let snapshot: Vec<(String, Arc<PooledSession>)> = {
            let sessions = self.inner.sessions.lock().await;
            sessions
                .iter()
                .map(|(k, s)| (k.clone(), s.clone()))
                .collect()
        };
        let now = Instant::now();
        let mut reaped = 0usize;

        for (key, session) in snapshot {
            if let Ok(mut guard) = session.client.try_lock() {
                let expired = session.is_idle_expired(now);
                let usable = guard.as_mut().is_some_and(McpClient::is_usable);
                if expired || !usable {
                    let client = guard.take();
                    drop(guard);
                    self.remove_if_same(&key, &session).await;
                    close_best_effort(&key, client).await;
                    reaped += 1;
                }
            }
        }

        // Prune idle per-key single-flight locks that no caller holds.
        let mut init_locks = self.inner.init_locks.lock().await;
        init_locks.retain(|_, lock| Arc::strong_count(lock) > 1);

        reaped
    }

    /// List secret-free diagnostic snapshots of currently pooled sessions.
    pub async fn list_sessions(&self) -> Vec<McpSessionSnapshot> {
        let snapshot: Vec<(String, Arc<PooledSession>)> = {
            let sessions = self.inner.sessions.lock().await;
            sessions
                .iter()
                .map(|(k, s)| (k.clone(), s.clone()))
                .collect()
        };
        let now = Instant::now();
        let mut out: Vec<McpSessionSnapshot> = snapshot
            .into_iter()
            .map(|(key, session)| session.snapshot(&key, now))
            .collect();
        out.sort_by(|a, b| a.session_key.cmp(&b.session_key));
        out
    }

    /// Shut down the pool, waking any idle reaper and closing all active sessions.
    /// Subsequent connection attempts fail with [`McpError::Disconnected`].
    pub async fn shutdown(&self) {
        self.inner.shutdown.store(true, Ordering::Release);
        self.inner.shutdown_notify.notify_waiters();
        let drained: Vec<(String, Arc<PooledSession>)> = {
            let mut sessions = self.inner.sessions.lock().await;
            sessions.drain().collect()
        };
        self.inner.exclusive_owners.lock().await.clear();
        for (key, session) in drained {
            let client = session.client.lock().await.take();
            close_best_effort(&key, client).await;
        }
    }

    async fn lookup(&self, session_key: &str) -> Option<Arc<PooledSession>> {
        self.inner.sessions.lock().await.get(session_key).cloned()
    }

    async fn get_or_connect(
        &self,
        session_key: &str,
        options: McpConnectOptions,
        policy: &McpSessionPolicy,
    ) -> Result<Arc<PooledSession>, McpError> {
        if self.inner.shutdown.load(Ordering::Acquire) {
            return Err(McpError::Disconnected);
        }
        if session_key.trim().is_empty() {
            return Err(McpError::Configuration);
        }

        // Fast path: already pooled.
        if let Some(existing) = self.lookup(session_key).await {
            existing.update_policy_on_reuse(policy);
            return Ok(existing);
        }

        // Single-flight cold initialization per session_key.
        let init_lock = {
            let mut locks = self.inner.init_locks.lock().await;
            locks
                .entry(session_key.to_string())
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        };
        let _init_guard = init_lock.lock().await;

        if self.inner.shutdown.load(Ordering::Acquire) {
            return Err(McpError::Disconnected);
        }
        if let Some(existing) = self.lookup(session_key).await {
            existing.update_policy_on_reuse(policy);
            return Ok(existing);
        }

        // Evict any conflicting sessions that own overlapping exclusive resource keys.
        let exclusive_keys = policy.normalized_exclusive_keys();
        if !exclusive_keys.is_empty() {
            let conflicting_owners: Vec<String> = {
                let owners = self.inner.exclusive_owners.lock().await;
                let mut set = BTreeSet::new();
                for ex_key in &exclusive_keys {
                    if let Some(owner) = owners.get(ex_key) {
                        if owner != session_key {
                            set.insert(owner.clone());
                        }
                    }
                }
                set.into_iter().collect()
            };
            for owner in conflicting_owners {
                debug!(
                    evicted_session = %owner,
                    new_session = %session_key,
                    "evicting conflicting MCP session holding overlapping exclusive resource key"
                );
                let _ = self.evict(&owner).await;
            }
        }

        let client = McpClient::connect(options).await?;

        // Re-check shutdown after async connect so no orphan session survives shutdown.
        if self.inner.shutdown.load(Ordering::Acquire) {
            let _ = client.close().await;
            return Err(McpError::Disconnected);
        }

        let pooled = Arc::new(PooledSession::new(client, policy));
        {
            let mut sessions = self.inner.sessions.lock().await;
            sessions.insert(session_key.to_string(), pooled.clone());
        }
        if !exclusive_keys.is_empty() {
            let mut owners = self.inner.exclusive_owners.lock().await;
            for ex_key in exclusive_keys {
                owners.insert(ex_key, session_key.to_string());
            }
        }
        Ok(pooled)
    }

    async fn remove_if_same(&self, session_key: &str, target: &Arc<PooledSession>) {
        let removed = {
            let mut sessions = self.inner.sessions.lock().await;
            match sessions.get(session_key) {
                Some(current) if Arc::ptr_eq(current, target) => {
                    sessions.remove(session_key);
                    true
                }
                _ => false,
            }
        };
        if removed {
            self.clear_exclusive_keys_for(session_key).await;
        }
    }

    async fn clear_exclusive_keys_for(&self, session_key: &str) {
        let mut owners = self.inner.exclusive_owners.lock().await;
        owners.retain(|_, owner| owner != session_key);
    }
}

fn touch_session(session: &PooledSession) {
    let mut meta = session.meta.lock().unwrap();
    meta.last_used = Instant::now();
    meta.reuse_count = meta.reuse_count.saturating_add(1);
}

async fn close_best_effort(session_key: &str, client: Option<McpClient>) {
    if let Some(client) = client {
        if let Err(error) = client.close().await {
            warn!(
                session_key = %session_key,
                %error,
                "failed closing evicted MCP pooled session"
            );
        }
    }
}
