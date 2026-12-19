//! Connection-level routing for SEP-3415 `events/stream` push subscriptions.
//!
//! Every open subscription on one connection shares a single reader: the
//! stdio stdout loop or one Streamable HTTP response. [`StreamRouter`] maps
//! each `notifications/events/*` message to the stream that owns its
//! `_meta["io.modelcontextprotocol/subscriptionId"]` and delivers the final
//! `events/stream` response to the same stream. Each stream owns a bounded
//! mailbox, so the shared reader never waits on a consumer.
//!
//! Events notifications whose subscription id is missing, unknown or already
//! closed are dropped and counted. They are never broadcast and never enter
//! the shared notification queue.
//!
//! `notifications/events/terminated` ends its stream as soon as it is routed:
//! the route is removed and its cancellation released under the route table
//! lock, so the termination is delivered once, a later final response or late
//! notification finds nothing to deliver to, and a consumer close has nothing
//! left to cancel.

use crate::types::{JsonRpcNotification, JsonRpcResponse, RequestId};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::{mpsc, watch};

/// Subscription id key carried by `notifications/events/*` params.
const SUBSCRIPTION_ID_KEY: &str = "io.modelcontextprotocol/subscriptionId";
const EVENTS_METHOD_PREFIX: &str = "notifications/events/";
const TERMINATED_METHOD: &str = "notifications/events/terminated";
const HEARTBEAT_METHOD: &str = "notifications/events/heartbeat";

/// Cancels one stream at its transport: `notifications/cancelled` on stdio,
/// or an aborted response reader on Streamable HTTP. Never blocks.
pub(crate) type StreamCancelHook = Arc<dyn Fn() + Send + Sync>;

/// Runs a stream's transport cancellation at most once, whether it is
/// triggered by the consumer, an overflow, or a disconnect. A hook that the
/// server made unnecessary is released without running.
#[derive(Default)]
struct CancelOnce(Mutex<Option<StreamCancelHook>>);

impl CancelOnce {
    fn fire(&self) {
        if let Some(cancel) = self.take() {
            cancel();
        }
    }

    /// Release the cancellation without running it: the server already ended
    /// the request, so the transport has nothing left to cancel.
    fn disarm(&self) {
        self.take();
    }

    fn take(&self) -> Option<StreamCancelHook> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

/// How a push subscription ended.
#[derive(Debug, Clone)]
pub(crate) enum StreamEnd {
    /// The server sent `notifications/events/terminated`.
    Terminated,
    /// The server sent the final `events/stream` response, successful or not.
    Response(JsonRpcResponse),
    /// The connection or the response ended without a final response, so the
    /// server-side subscription state is unknown.
    Disconnected,
    /// The consumer fell behind, the bounded mailbox overflowed, and events
    /// were lost.
    Overflow,
}

/// One frame delivered to a stream.
#[derive(Debug)]
pub(crate) enum StreamFrame {
    /// A `notifications/events/*` message addressed to this subscription.
    Event(JsonRpcNotification),
    /// The stream ended. Delivered exactly once, after every buffered frame.
    Ended(StreamEnd),
}

/// What the shared reader did with one notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NotificationDisposition {
    /// Delivered to, or dropped for, the stream that owns the subscription id.
    Routed,
    /// A `notifications/events/terminated` that ended the stream owning the
    /// request id. Nothing more is routed to it.
    Terminated(RequestId),
    /// An events notification with a missing, unknown or closed subscription
    /// id. Dropped and counted.
    Dropped,
    /// Not an events notification; belongs to the shared notification queue.
    Unrelated,
}

struct Route {
    frames: mpsc::Sender<StreamFrame>,
    end: watch::Sender<Option<StreamEnd>>,
    cancel: Arc<CancelOnce>,
}

/// Per-connection table of open push subscriptions.
pub(crate) struct StreamRouter {
    routes: Mutex<HashMap<RequestId, Route>>,
    /// Events notifications dropped because their subscription id was
    /// missing, unknown or already closed.
    dropped: AtomicU64,
}

impl fmt::Debug for StreamRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamRouter")
            .field("open_streams", &self.routes().len())
            .field("dropped_notifications", &self.dropped_notifications())
            .finish()
    }
}

impl Default for StreamRouter {
    fn default() -> Self {
        Self {
            routes: Mutex::new(HashMap::new()),
            dropped: AtomicU64::new(0),
        }
    }
}

impl StreamRouter {
    /// Register a stream before its `events/stream` request is written, so
    /// notifications that arrive early are queued for this stream instead of
    /// being treated as unknown.
    pub fn register(
        self: &Arc<Self>,
        request_id: RequestId,
        capacity: usize,
        cancel: Option<StreamCancelHook>,
    ) -> RoutedStream {
        let (frames, receiver) = mpsc::channel(capacity.max(1));
        let (end, end_receiver) = watch::channel(None);
        let cancel = Arc::new(CancelOnce(Mutex::new(cancel)));
        self.routes().insert(
            request_id.clone(),
            Route {
                frames,
                end,
                cancel: Arc::clone(&cancel),
            },
        );
        RoutedStream {
            router: Arc::clone(self),
            request_id,
            receiver,
            end: end_receiver,
            cancel,
            disconnected: false,
            ended: false,
        }
    }

    /// Route one notification read from the connection.
    pub fn route_notification(
        &self,
        notification: &JsonRpcNotification,
    ) -> NotificationDisposition {
        if !notification.method.starts_with(EVENTS_METHOD_PREFIX) {
            return NotificationDisposition::Unrelated;
        }
        let mut routes = self.routes();
        let Some(request_id) = owner(notification.params.as_ref(), &routes) else {
            self.count_dropped();
            return NotificationDisposition::Dropped;
        };
        if notification.method == TERMINATED_METHOD {
            // The server ended the subscription. Buffered frames are still
            // delivered first; the termination itself becomes the end frame
            // and is not mailbox data, so a full mailbox does not overflow.
            return if Self::settle(&mut routes, &request_id, StreamEnd::Terminated) {
                NotificationDisposition::Terminated(request_id)
            } else {
                self.count_dropped();
                NotificationDisposition::Dropped
            };
        }
        // A heartbeat is a liveness hint, not data: when the mailbox is full
        // it is dropped so that a slow consumer does not fail the stream.
        let coalescible = notification.method == HEARTBEAT_METHOD;
        let outcome = match routes.get(&request_id) {
            None => Outcome::Dropped,
            Some(route) => {
                match route
                    .frames
                    .try_send(StreamFrame::Event(notification.clone()))
                {
                    Ok(()) => Outcome::Routed,
                    Err(mpsc::error::TrySendError::Full(_)) if coalescible => Outcome::Routed,
                    Err(mpsc::error::TrySendError::Full(_)) => Outcome::Overflow,
                    // The consumer already released the stream.
                    Err(mpsc::error::TrySendError::Closed(_)) => Outcome::Dropped,
                }
            }
        };
        // Settle while the route table is still locked, so the overflowed
        // stream cannot be closed or finished in between.
        if matches!(outcome, Outcome::Overflow) {
            Self::settle(&mut routes, &request_id, StreamEnd::Overflow);
        }
        match outcome {
            Outcome::Routed | Outcome::Overflow => NotificationDisposition::Routed,
            Outcome::Dropped => {
                self.count_dropped();
                NotificationDisposition::Dropped
            }
        }
    }

    /// Deliver the final response of a registered stream. Returns `false`
    /// when no stream owns the id, which leaves the response to the regular
    /// request path.
    pub fn route_response(&self, response: &JsonRpcResponse) -> bool {
        Self::settle(
            &mut self.routes(),
            &response.id,
            StreamEnd::Response(response.clone()),
        )
    }

    /// End every open stream and cancel its transport resources. Used when
    /// the connection closes or the client is released.
    pub fn disconnect_all(&self) {
        let routes: Vec<Route> = self.routes().drain().map(|(_, route)| route).collect();
        for route in routes {
            let _ = route.end.send(Some(StreamEnd::Disconnected));
            route.cancel.fire();
        }
    }

    /// Events notifications dropped so far because their subscription id was
    /// missing, unknown or already closed.
    pub fn dropped_notifications(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// End one registered stream with `end`. A no-op when no stream owns the id.
    pub fn finish(&self, request_id: &RequestId, end: StreamEnd) {
        Self::settle(&mut self.routes(), request_id, end);
    }

    /// End the stream that owns `request_id` and release its cancellation,
    /// both under the locked route table `routes`. Returns `false` when no
    /// stream owns the id. Because the caller keeps the table locked, a
    /// concurrent close either wins and cancels the stream itself or finds
    /// nothing left to do.
    fn settle(
        routes: &mut HashMap<RequestId, Route>,
        request_id: &RequestId,
        end: StreamEnd,
    ) -> bool {
        let Some(route) = routes.remove(request_id) else {
            return false;
        };
        match &end {
            // The transport-level stream is still open; release it too.
            StreamEnd::Overflow => route.cancel.fire(),
            // The server already ended the request, so a later close by the
            // consumer must not cancel it.
            StreamEnd::Terminated | StreamEnd::Response(_) | StreamEnd::Disconnected => {
                route.cancel.disarm()
            }
        }
        let _ = route.end.send(Some(end));
        true
    }

    fn count_dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    fn routes(&self) -> MutexGuard<'_, HashMap<RequestId, Route>> {
        self.routes.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Receiver side of one open push subscription.
pub(crate) struct RoutedStream {
    router: Arc<StreamRouter>,
    request_id: RequestId,
    receiver: mpsc::Receiver<StreamFrame>,
    end: watch::Receiver<Option<StreamEnd>>,
    cancel: Arc<CancelOnce>,
    /// Set when the end signal was released without an end frame.
    disconnected: bool,
    /// Whether the end frame was already handed to the consumer.
    ended: bool,
}

impl fmt::Debug for RoutedStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoutedStream")
            .field("request_id", &self.request_id)
            .field("ended", &self.ended)
            .finish()
    }
}

impl RoutedStream {
    /// Wait for the next frame. Buffered frames are delivered in arrival
    /// order, then the end frame once, then `None`.
    pub async fn recv(&mut self) -> Option<StreamFrame> {
        loop {
            if let Ok(frame) = self.receiver.try_recv() {
                return Some(frame);
            }
            if self.ended {
                return None;
            }
            if let Some(end) = self.pending_end() {
                self.ended = true;
                return Some(StreamFrame::Ended(end));
            }
            tokio::select! {
                biased;
                frame = self.receiver.recv() => match frame {
                    Some(frame) => return Some(frame),
                    // The sender is gone, so an end frame follows; its
                    // absence is itself a disconnect.
                    None => {
                        if self.end.changed().await.is_err() {
                            self.disconnected = true;
                        }
                    }
                },
                changed = self.end.changed() => {
                    if changed.is_err() {
                        self.disconnected = true;
                    }
                }
            }
        }
    }

    /// Stop routing to this stream and cancel it at the transport. Frames
    /// that arrive later for its id are dropped and counted. A stream the
    /// server already ended has nothing left to cancel.
    pub fn close(mut self) {
        self.detach();
    }

    fn detach(&mut self) {
        // Remove and fire under one lock: a stream the server just ended is
        // either cancelled here or was already released by `settle`.
        let mut routes = self.router.routes();
        routes.remove(&self.request_id);
        self.cancel.fire();
    }

    fn pending_end(&self) -> Option<StreamEnd> {
        if let Some(end) = self.end.borrow().clone() {
            return Some(end);
        }
        self.disconnected.then_some(StreamEnd::Disconnected)
    }
}

impl Drop for RoutedStream {
    fn drop(&mut self) {
        self.detach();
    }
}

enum Outcome {
    Routed,
    Dropped,
    Overflow,
}

/// Resolve the registered stream that a subscription id addresses. Servers
/// may echo a numeric request id as a number or as the matching string.
fn owner(params: Option<&Value>, routes: &HashMap<RequestId, Route>) -> Option<RequestId> {
    let subscription = params?.get("_meta")?.get(SUBSCRIPTION_ID_KEY)?;
    match subscription {
        Value::Number(number) => number
            .as_i64()
            .map(RequestId::Number)
            .filter(|id| routes.contains_key(id)),
        Value::String(text) => {
            let id = RequestId::String(text.clone());
            if routes.contains_key(&id) {
                return Some(id);
            }
            text.parse::<i64>()
                .ok()
                .map(RequestId::Number)
                .filter(|id| routes.contains_key(id))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    const EVENT: &str = "notifications/events/event";
    const HEARTBEAT: &str = "notifications/events/heartbeat";

    fn notification(subscription: Option<Value>, method: &str) -> JsonRpcNotification {
        let mut params = json!({"eventId": "e1"});
        if let Some(subscription) = subscription {
            params["_meta"] = json!({SUBSCRIPTION_ID_KEY: subscription});
        }
        serde_json::from_value(json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .unwrap()
    }

    fn response(id: i64) -> JsonRpcResponse {
        serde_json::from_value(json!({"jsonrpc": "2.0", "id": id, "result": {}})).unwrap()
    }

    /// Register a stream whose cancellation is counted.
    fn counting(
        router: &Arc<StreamRouter>,
        id: i64,
        capacity: usize,
    ) -> (RoutedStream, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        let hook = {
            let count = Arc::clone(&count);
            Arc::new(move || {
                count.fetch_add(1, Ordering::Relaxed);
            })
        };
        (
            router.register(RequestId::Number(id), capacity, Some(hook)),
            count,
        )
    }

    async fn subscription_of(stream: &mut RoutedStream) -> Value {
        match tokio::time::timeout(Duration::from_secs(5), stream.recv())
            .await
            .expect("the stream reader hung")
        {
            Some(StreamFrame::Event(notification)) => {
                notification.params.unwrap()["_meta"][SUBSCRIPTION_ID_KEY].clone()
            }
            other => panic!("expected an event, got {other:?}"),
        }
    }

    async fn expect_open(stream: &mut RoutedStream) {
        assert!(
            tokio::time::timeout(Duration::from_millis(50), stream.recv())
                .await
                .is_err(),
            "the stream should still be open"
        );
    }

    async fn expect_end(stream: &mut RoutedStream, matches: impl Fn(&StreamEnd) -> bool) {
        let frame = tokio::time::timeout(Duration::from_secs(5), stream.recv())
            .await
            .expect("the stream reader hung");
        match frame {
            Some(StreamFrame::Ended(end)) => assert!(matches(&end), "unexpected end"),
            other => panic!("expected an end frame, got {other:?}"),
        }
        assert!(stream.recv().await.is_none());
    }

    #[tokio::test]
    async fn routes_by_subscription_id_as_number_or_string() {
        let router = Arc::new(StreamRouter::default());
        let (mut first, _) = counting(&router, 1, 4);
        let (mut second, _) = counting(&router, 2, 4);

        assert_eq!(
            router.route_notification(&notification(Some(json!(2)), EVENT)),
            NotificationDisposition::Routed
        );
        assert_eq!(
            router.route_notification(&notification(Some(json!("1")), EVENT)),
            NotificationDisposition::Routed
        );
        assert_eq!(
            router.route_notification(&notification(Some(json!(1)), HEARTBEAT)),
            NotificationDisposition::Routed
        );
        assert_eq!(
            router.route_notification(&notification(
                Some(json!(3)),
                "notifications/tools/list_changed"
            )),
            NotificationDisposition::Unrelated
        );
        // The server echoed the first id as a string; the heartbeat carries a number.
        assert_eq!(subscription_of(&mut first).await, json!("1"));
        assert_eq!(subscription_of(&mut second).await, 2);
        assert_eq!(subscription_of(&mut first).await, 1);
        assert_eq!(router.dropped_notifications(), 0);
    }

    #[tokio::test]
    async fn a_full_mailbox_overflows_only_its_own_stream() {
        let router = Arc::new(StreamRouter::default());
        let (mut full, full_cancels) = counting(&router, 1, 1);
        let (mut other, other_cancels) = counting(&router, 2, 1);

        assert_eq!(
            router.route_notification(&notification(Some(json!(1)), EVENT)),
            NotificationDisposition::Routed
        );
        assert_eq!(
            router.route_notification(&notification(Some(json!(1)), EVENT)),
            NotificationDisposition::Routed
        );
        // The overflowed stream is detached and its transport is released once.
        assert_eq!(
            router.route_notification(&notification(Some(json!(1)), EVENT)),
            NotificationDisposition::Dropped
        );
        assert_eq!(full_cancels.load(Ordering::Relaxed), 1);
        // The other stream is unaffected.
        assert_eq!(
            router.route_notification(&notification(Some(json!(2)), EVENT)),
            NotificationDisposition::Routed
        );
        assert_eq!(router.dropped_notifications(), 1);

        assert_eq!(subscription_of(&mut full).await, 1);
        expect_end(&mut full, |end| matches!(end, StreamEnd::Overflow)).await;
        assert_eq!(subscription_of(&mut other).await, 2);
        expect_open(&mut other).await;
        drop(full);
        assert_eq!(full_cancels.load(Ordering::Relaxed), 1);
        assert_eq!(other_cancels.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn heartbeats_are_dropped_while_the_mailbox_is_full() {
        let router = Arc::new(StreamRouter::default());
        let (mut stream, cancels) = counting(&router, 1, 1);

        for method in [EVENT, HEARTBEAT, HEARTBEAT] {
            assert_eq!(
                router.route_notification(&notification(Some(json!(1)), method)),
                NotificationDisposition::Routed
            );
        }
        assert_eq!(subscription_of(&mut stream).await, 1);
        // The heartbeats were dropped and no end frame was queued.
        expect_open(&mut stream).await;
        assert_eq!(router.dropped_notifications(), 0);
        assert_eq!(cancels.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn events_notifications_without_a_live_subscription_are_dropped() {
        let router = Arc::new(StreamRouter::default());
        let (_stream, _) = counting(&router, 1, 4);

        for subscription in [None, Some(json!(9)), Some(json!("1.0")), Some(json!(true))] {
            assert_eq!(
                router.route_notification(&notification(subscription, EVENT)),
                NotificationDisposition::Dropped
            );
        }
        assert_eq!(router.dropped_notifications(), 4);
        // Traffic for a live subscription still arrives.
        assert_eq!(
            router.route_notification(&notification(Some(json!(1)), EVENT)),
            NotificationDisposition::Routed
        );
    }

    #[tokio::test]
    async fn the_final_response_ends_the_stream_without_cancelling_it() {
        let router = Arc::new(StreamRouter::default());
        let (mut stream, cancels) = counting(&router, 7, 4);

        assert!(!router.route_response(&response(8)));
        assert!(router.route_response(&response(7)));
        // Late traffic for the finished subscription is dropped.
        assert_eq!(
            router.route_notification(&notification(Some(json!(7)), EVENT)),
            NotificationDisposition::Dropped
        );
        expect_end(&mut stream, |end| {
            matches!(end, StreamEnd::Response(response) if response.id == RequestId::Number(7))
        })
        .await;
        assert_eq!(cancels.load(Ordering::Relaxed), 0);
        assert_eq!(router.dropped_notifications(), 1);
    }

    #[tokio::test]
    async fn closing_a_stream_the_server_already_ended_sends_no_cancellation() {
        let router = Arc::new(StreamRouter::default());
        let (stream, cancels) = counting(&router, 7, 4);

        assert!(router.route_response(&response(7)));
        // The consumer closed the stream before reading its end frame.
        stream.close();
        assert_eq!(cancels.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn closing_a_stream_detaches_it_and_cancels_once() {
        let router = Arc::new(StreamRouter::default());
        let (mut stream, cancels) = counting(&router, 1, 4);
        assert_eq!(
            router.route_notification(&notification(Some(json!(1)), EVENT)),
            NotificationDisposition::Routed
        );

        assert_eq!(subscription_of(&mut stream).await, 1);
        stream.close();
        assert_eq!(
            router.route_notification(&notification(Some(json!(1)), EVENT)),
            NotificationDisposition::Dropped
        );
        assert_eq!(cancels.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn a_disconnect_ends_every_stream_and_releases_each_transport() {
        let router = Arc::new(StreamRouter::default());
        let (mut first, first_cancels) = counting(&router, 1, 4);
        let (mut second, second_cancels) = counting(&router, 2, 4);

        router.disconnect_all();
        for stream in [&mut first, &mut second] {
            expect_end(stream, |end| matches!(end, StreamEnd::Disconnected)).await;
        }
        assert_eq!(first_cancels.load(Ordering::Relaxed), 1);
        assert_eq!(second_cancels.load(Ordering::Relaxed), 1);
        // Nothing is registered any more.
        assert_eq!(
            router.route_notification(&notification(Some(json!(1)), EVENT)),
            NotificationDisposition::Dropped
        );
        assert!(!router.route_response(&response(2)));
    }

    fn terminated(subscription: i64) -> JsonRpcNotification {
        notification(Some(json!(subscription)), "notifications/events/terminated")
    }

    #[tokio::test]
    async fn a_terminated_notification_ends_its_stream_once_without_cancelling() {
        let router = Arc::new(StreamRouter::default());
        let (mut stream, cancels) = counting(&router, 7, 1);
        let (mut other, other_cancels) = counting(&router, 8, 4);
        assert_eq!(
            router.route_notification(&notification(Some(json!(7)), EVENT)),
            NotificationDisposition::Routed
        );

        // The mailbox of one is full: a termination is not mailbox data.
        assert_eq!(
            router.route_notification(&terminated(7)),
            NotificationDisposition::Terminated(RequestId::Number(7))
        );
        // Late traffic and the final response find no stream.
        assert_eq!(
            router.route_notification(&notification(Some(json!(7)), EVENT)),
            NotificationDisposition::Dropped
        );
        assert!(!router.route_response(&response(7)));
        assert_eq!(cancels.load(Ordering::Relaxed), 0);

        // The frame buffered before the termination is delivered first.
        assert_eq!(subscription_of(&mut stream).await, 7);
        expect_end(&mut stream, |end| matches!(end, StreamEnd::Terminated)).await;
        // Closing afterwards has nothing left to cancel.
        stream.close();
        assert_eq!(cancels.load(Ordering::Relaxed), 0);
        assert_eq!(router.dropped_notifications(), 1);

        // The other stream is unaffected.
        assert_eq!(
            router.route_notification(&notification(Some(json!(8)), EVENT)),
            NotificationDisposition::Routed
        );
        assert_eq!(subscription_of(&mut other).await, 8);
        expect_open(&mut other).await;
        assert_eq!(other_cancels.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_terminated_notification_without_a_live_subscription_is_dropped() {
        let router = Arc::new(StreamRouter::default());
        let (_stream, cancels) = counting(&router, 7, 4);

        assert_eq!(
            router.route_notification(&terminated(9)),
            NotificationDisposition::Dropped
        );
        assert_eq!(router.dropped_notifications(), 1);
        assert_eq!(cancels.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_final_response_racing_a_consumer_close_is_settled_once() {
        let router = Arc::new(StreamRouter::default());

        // The consumer closes first: the route is gone and the request was
        // cancelled once. A final response that arrives afterwards is not
        // swallowed as the end of the closed stream and cancels nothing more.
        let (stream, cancels) = counting(&router, 9, 4);
        stream.close();
        assert_eq!(cancels.load(Ordering::Relaxed), 1);
        assert!(!router.route_response(&response(9)));
        assert_eq!(
            router.route_notification(&notification(Some(json!(9)), EVENT)),
            NotificationDisposition::Dropped
        );
        assert_eq!(cancels.load(Ordering::Relaxed), 1);

        // The final response wins instead: it ends the stream once and a
        // later close by the consumer has nothing left to cancel.
        let (mut stream, cancels) = counting(&router, 10, 4);
        assert!(router.route_response(&response(10)));
        assert!(!router.route_response(&response(10)));
        expect_end(&mut stream, |end| matches!(end, StreamEnd::Response(_))).await;
        stream.close();
        assert_eq!(cancels.load(Ordering::Relaxed), 0);
    }
}
