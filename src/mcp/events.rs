//! Per-session JSON-RPC event subscriptions (`desktop/subscribe`, `desktop/unsubscribe`)
//! and best-effort `notifications/desktop/event` delivery (`docs/PROTOCOL.md` §5).
//!
//! Design goals:
//! - Plain MCP clients that never subscribe receive zero unsolicited messages.
//! - Slow readers never block the daemon or other sessions: each session owns a bounded
//!   queue (`SESSION_EVENT_QUEUE_CAP`); overflows drop the oldest queued events and record
//!   `dropped`, delivering `{"type":"events.dropped","count":N}` once the reader catches up.
//! - Compositor window-event streams (Hyprland `.socket2.sock`, Sway IPC) run lazily only
//!   while at least one session is subscribed to `"window"`.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use tokio::task::{AbortHandle, JoinHandle};

use super::SharedDaemon;
use super::screen_request::{RequestStatus, ScreenRequestSnapshot};
use crate::backends::WindowEvent;

pub const TOPIC_WINDOW: &str = "window";
pub const TOPIC_SCREEN: &str = "screen";
pub const TOPIC_OVERLAY: &str = "overlay";
pub const EVENT_METHOD: &str = "notifications/desktop/event";
pub const SESSION_EVENT_QUEUE_CAP: usize = 64;

#[derive(Default)]
struct QueueState {
    events: VecDeque<Value>,
    dropped: u64,
    closed: bool,
}

/// Bounded, non-blocking per-session outbound event queue.
pub struct SessionEventChannel {
    cap: usize,
    state: Mutex<QueueState>,
    notify: Notify,
}

impl SessionEventChannel {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            state: Mutex::new(QueueState::default()),
            notify: Notify::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Enqueue a notification without blocking. When full, drops the oldest queued event and
    /// increments the dropped counter so the client receives `events.dropped` on catch-up.
    pub fn push(&self, notification: Value) {
        let mut q = self.lock();
        if q.closed {
            return;
        }
        if q.events.len() >= self.cap {
            q.events.pop_front();
            q.dropped = q.dropped.saturating_add(1);
        }
        q.events.push_back(notification);
        drop(q);
        self.notify.notify_one();
    }

    /// Wait for the next notification (or `events.dropped` summary), returning `None` once closed
    /// and drained.
    pub async fn next(&self) -> Option<Value> {
        loop {
            // Register waiter before taking the lock to guarantee zero lost wakeups.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let mut q = self.lock();
                if q.dropped > 0 {
                    let count = std::mem::take(&mut q.dropped);
                    return Some(dropped_notification(count));
                }
                if let Some(ev) = q.events.pop_front() {
                    return Some(ev);
                }
                if q.closed {
                    return None;
                }
            }

            notified.await;
        }
    }

    /// Close this channel: no further events are accepted, and `next()` returns `None` once
    /// drained.
    pub fn close(&self) {
        let mut q = self.lock();
        q.closed = true;
        q.events.clear();
        q.dropped = 0;
        drop(q);
        self.notify.notify_waiters();
    }
}

fn event_notification(params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": EVENT_METHOD,
        "params": params,
    })
}

pub fn dropped_notification(count: u64) -> Value {
    event_notification(json!({
        "type": "events.dropped",
        "count": count,
    }))
}

pub fn window_notification(ev: &WindowEvent) -> Value {
    event_notification(json!({
        "topic": TOPIC_WINDOW,
        "type": ev.kind.as_event_type(),
        "window_id": ev.window_id,
        "class": ev.class,
        "title": ev.title,
        "workspace": ev.workspace,
    }))
}

pub fn screen_request_notification(snap: &ScreenRequestSnapshot) -> Value {
    let mut params = serde_json::Map::new();
    params.insert("topic".into(), json!(TOPIC_SCREEN));
    params.insert("type".into(), json!("screen.request"));
    params.insert("request_id".into(), json!(snap.request_id));
    params.insert("window_id".into(), json!(snap.window_id));
    params.insert("status".into(), json!(snap.status));
    params.insert("note".into(), json!(snap.note));
    if matches!(snap.status, RequestStatus::Done | RequestStatus::Aborted)
        || !snap.results.is_empty()
    {
        params.insert("results".into(), json!(snap.results));
    }
    if let Some(ms) = snap.lease_ms {
        params.insert("lease_ms".into(), json!(ms));
    }
    if let Some(step) = snap.aborted_at_step {
        params.insert("aborted_at_step".into(), json!(step));
    }
    event_notification(Value::Object(params))
}

/// Lifecycle state emitted on `screen.handover` events (`docs/PROTOCOL.md` §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoverEventState {
    Offered,
    Granted,
    Estimate,
    Ended,
}

impl HandoverEventState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Offered => "offered",
            Self::Granted => "granted",
            Self::Estimate => "estimate",
            Self::Ended => "ended",
        }
    }
}

/// Payload for an owner-scoped `screen.handover` event.
#[derive(Debug, Clone)]
pub struct HandoverEvent {
    pub session_id: u64,
    pub request_id: String,
    pub window_id: String,
    pub state: HandoverEventState,
    pub estimate_s: Option<u64>,
    pub reason: Option<String>,
    pub note: String,
}

pub fn screen_handover_notification(ev: &HandoverEvent) -> Value {
    let mut params = serde_json::Map::new();
    params.insert("topic".into(), json!(TOPIC_SCREEN));
    params.insert("type".into(), json!("screen.handover"));
    params.insert("request_id".into(), json!(ev.request_id));
    params.insert("window_id".into(), json!(ev.window_id));
    params.insert("state".into(), json!(ev.state.as_str()));
    if let Some(est) = ev.estimate_s {
        params.insert("estimate_s".into(), json!(est));
    }
    if let Some(reason) = &ev.reason {
        params.insert("reason".into(), json!(reason));
    }
    params.insert("note".into(), json!(ev.note));
    event_notification(Value::Object(params))
}

pub fn overlay_choice_notification(id: &str, choice: &str) -> Value {
    event_notification(json!({
        "topic": TOPIC_OVERLAY,
        "type": "overlay.choice",
        "id": id,
        "choice": choice,
    }))
}

pub fn overlay_dismissed_notification(id: &str) -> Value {
    event_notification(json!({
        "topic": TOPIC_OVERLAY,
        "type": "overlay.dismissed",
        "id": id,
    }))
}

pub fn overlay_expired_notification(id: &str) -> Value {
    event_notification(json!({
        "topic": TOPIC_OVERLAY,
        "type": "overlay.expired",
        "id": id,
    }))
}

pub fn overlay_stop_notification(id: &str) -> Value {
    event_notification(json!({
        "topic": TOPIC_OVERLAY,
        "type": "overlay.stop",
        "id": id,
    }))
}

struct SessionSub {
    topics: BTreeSet<String>,
    channel: Arc<SessionEventChannel>,
}

#[derive(Default)]
struct BrokerInner {
    sessions: HashMap<u64, SessionSub>,
    /// Internal activity listeners (used by `settle: "auto"` to share the single compositor
    /// window-event stream without opening duplicate Hyprland/Sway sockets).
    window_activity: HashMap<u64, mpsc::Sender<()>>,
    next_activity_id: u64,
    window_watcher: Option<(u64, AbortHandle)>,
    watcher_gen: u64,
}

impl BrokerInner {
    fn has_window_subscribers(&self) -> bool {
        !self.window_activity.is_empty()
            || self
                .sessions
                .values()
                .any(|s| s.topics.contains(TOPIC_WINDOW))
    }

    fn stop_window_watcher(&mut self) {
        if let Some((_, abort)) = self.window_watcher.take() {
            abort.abort();
        }
    }
}

/// RAII guard unregistering a `settle: "auto"` window-activity listener on drop.
pub struct WindowActivityGuard {
    daemon: Arc<SharedDaemon>,
    id: u64,
}

impl Drop for WindowActivityGuard {
    fn drop(&mut self) {
        self.daemon.events.remove_window_activity_listener(self.id);
    }
}

/// Ensures the backend's window-event reader task is aborted whenever the forwarder task is
/// aborted or exits.
struct AbortOnDrop(Option<JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Daemon-wide event hub routing `window` and `screen` notifications to subscribed sessions.
pub struct EventBroker {
    inner: Mutex<BrokerInner>,
}

impl Default for EventBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBroker {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(BrokerInner::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BrokerInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Register a new client session and return its outbound notification channel.
    pub fn register_session(&self, session_id: u64) -> Arc<SessionEventChannel> {
        let ch = Arc::new(SessionEventChannel::new(SESSION_EVENT_QUEUE_CAP));
        let mut st = self.lock();
        st.sessions.insert(
            session_id,
            SessionSub {
                topics: BTreeSet::new(),
                channel: Arc::clone(&ch),
            },
        );
        ch
    }

    /// Remove a disconnecting session, closing its channel and stopping the compositor window
    /// watcher if no `"window"` subscribers remain.
    pub fn unregister_session(&self, session_id: u64) {
        let mut st = self.lock();
        if let Some(sub) = st.sessions.remove(&session_id) {
            sub.channel.close();
        }
        if !st.has_window_subscribers() {
            st.stop_window_watcher();
        }
    }

    /// Add known supported topics from `requested` to `session_id`'s subscription set and return
    /// the session's active topics. Unknown or backend-unsupported topics are silently omitted.
    pub fn subscribe(
        &self,
        daemon: &Arc<SharedDaemon>,
        session_id: u64,
        requested: &[String],
    ) -> Vec<String> {
        let supports_window = daemon.backend.supports_window_events();
        let (active, start_window_watcher) = {
            let mut st = self.lock();
            let sub = st.sessions.entry(session_id).or_insert_with(|| SessionSub {
                topics: BTreeSet::new(),
                channel: Arc::new(SessionEventChannel::new(SESSION_EVENT_QUEUE_CAP)),
            });
            for topic in requested {
                let supported = match topic.as_str() {
                    TOPIC_SCREEN | TOPIC_OVERLAY => true,
                    TOPIC_WINDOW => supports_window,
                    _ => false,
                };
                if supported {
                    sub.topics.insert(topic.clone());
                }
            }
            let active: Vec<String> = sub.topics.iter().cloned().collect();
            let need_watcher = st.has_window_subscribers() && st.window_watcher.is_none();
            (active, need_watcher)
        };

        if start_window_watcher {
            self.ensure_window_watcher(daemon);
        }
        active
    }

    /// Remove `requested` topics from `session_id`'s subscription set and return its remaining
    /// active topics.
    pub fn unsubscribe(&self, session_id: u64, requested: &[String]) -> Vec<String> {
        let mut st = self.lock();
        let active = if let Some(sub) = st.sessions.get_mut(&session_id) {
            for topic in requested {
                sub.topics.remove(topic);
            }
            sub.topics.iter().cloned().collect()
        } else {
            Vec::new()
        };
        if !st.has_window_subscribers() {
            st.stop_window_watcher();
        }
        active
    }

    /// Attach a transient window-activity listener (`settle: "auto"`), reusing the single
    /// daemon-wide compositor window-event stream. Returns `None` when the backend does not
    /// support window events. Dropping the guard detaches it and stops the watcher if idle.
    pub fn add_window_activity_listener(
        &self,
        daemon: &Arc<SharedDaemon>,
        tx: mpsc::Sender<()>,
    ) -> Option<WindowActivityGuard> {
        if !daemon.backend.supports_window_events() {
            return None;
        }
        let (id, need_watcher) = {
            let mut st = self.lock();
            st.next_activity_id = st.next_activity_id.wrapping_add(1);
            let id = st.next_activity_id;
            st.window_activity.insert(id, tx);
            let need = st.window_watcher.is_none();
            (id, need)
        };
        if need_watcher {
            self.ensure_window_watcher(daemon);
        }
        Some(WindowActivityGuard {
            daemon: Arc::clone(daemon),
            id,
        })
    }

    fn remove_window_activity_listener(&self, id: u64) {
        let mut st = self.lock();
        st.window_activity.remove(&id);
        if !st.has_window_subscribers() {
            st.stop_window_watcher();
        }
    }

    /// Publish a compositor window event to every session subscribed to `"window"` and wake any
    /// active `settle: "auto"` watches.
    pub fn publish_window_event(&self, ev: &WindowEvent) {
        let notif = window_notification(ev);
        let (targets, activity_txs): (Vec<Arc<SessionEventChannel>>, Vec<mpsc::Sender<()>>) = {
            let mut st = self.lock();
            let targets = st
                .sessions
                .values()
                .filter(|s| s.topics.contains(TOPIC_WINDOW))
                .map(|s| Arc::clone(&s.channel))
                .collect();
            st.window_activity.retain(|_, tx| !tx.is_closed());
            let activity_txs = st.window_activity.values().cloned().collect();
            (targets, activity_txs)
        };
        for ch in targets {
            ch.push(notif.clone());
        }
        for tx in activity_txs {
            let _ = tx.try_send(());
        }
    }

    /// Publish a `screen.request` state-change event to the owning session if it subscribed to
    /// `"screen"`.
    pub fn publish_screen_event(&self, snap: &ScreenRequestSnapshot) {
        let target: Option<Arc<SessionEventChannel>> = {
            let st = self.lock();
            st.sessions
                .get(&snap.session_id)
                .filter(|s| s.topics.contains(TOPIC_SCREEN))
                .map(|s| Arc::clone(&s.channel))
        };
        if let Some(ch) = target {
            ch.push(screen_request_notification(snap));
        }
    }

    /// Publish a `screen.handover` lifecycle event (`offered`, `granted`, `estimate`, `ended`)
    /// to the owning session ONLY if it subscribed to `"screen"`.
    pub fn publish_handover_event(&self, ev: &HandoverEvent) {
        let target: Option<Arc<SessionEventChannel>> = {
            let st = self.lock();
            st.sessions
                .get(&ev.session_id)
                .filter(|s| s.topics.contains(TOPIC_SCREEN))
                .map(|s| Arc::clone(&s.channel))
        };
        if let Some(ch) = target {
            ch.push(screen_handover_notification(ev));
        }
    }

    fn publish_overlay_to_owner(&self, session_id: u64, notif: Value) {
        let target: Option<Arc<SessionEventChannel>> = {
            let st = self.lock();
            st.sessions
                .get(&session_id)
                .filter(|s| s.topics.contains(TOPIC_OVERLAY))
                .map(|s| Arc::clone(&s.channel))
        };
        if let Some(ch) = target {
            ch.push(notif);
        }
    }

    /// Publish an `overlay.choice` click event to the owning session only.
    pub fn publish_overlay_choice(&self, session_id: u64, id: &str, choice: &str) {
        self.publish_overlay_to_owner(session_id, overlay_choice_notification(id, choice));
    }

    /// Publish an `overlay.dismissed` event (`[×]` clicked) to the owning session only.
    pub fn publish_overlay_dismissed(&self, session_id: u64, id: &str) {
        self.publish_overlay_to_owner(session_id, overlay_dismissed_notification(id));
    }

    /// Publish an `overlay.expired` event (TTL ran out) to the owning session only.
    pub fn publish_overlay_expired(&self, session_id: u64, id: &str) {
        self.publish_overlay_to_owner(session_id, overlay_expired_notification(id));
    }

    /// Broadcast an `overlay.stop` event (`[Stop]` clicked; panic stop already engaged) to all
    /// sessions subscribed to `"overlay"` (`docs/PROTOCOL.md` §5).
    pub fn publish_overlay_stop(&self, id: &str) {
        let notif = overlay_stop_notification(id);
        let targets: Vec<Arc<SessionEventChannel>> = {
            let st = self.lock();
            st.sessions
                .values()
                .filter(|s| s.topics.contains(TOPIC_OVERLAY))
                .map(|s| Arc::clone(&s.channel))
                .collect()
        };
        for ch in targets {
            ch.push(notif.clone());
        }
    }

    /// Stop background watchers and close all session channels on daemon shutdown.
    pub fn shutdown(&self) {
        let mut st = self.lock();
        st.stop_window_watcher();
        st.window_activity.clear();
        for sub in st.sessions.values() {
            sub.channel.close();
        }
        st.sessions.clear();
    }

    fn ensure_window_watcher(&self, daemon: &Arc<SharedDaemon>) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut st = self.lock();
        if st.window_watcher.is_some() || !st.has_window_subscribers() {
            return;
        }
        st.watcher_gen = st.watcher_gen.wrapping_add(1);
        let generation = st.watcher_gen;
        let d = Arc::clone(daemon);
        let task = handle.spawn(async move {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let backend_handle = match d.backend.subscribe_window_events(tx).await {
                Ok(Some(h)) => h,
                Ok(None) => {
                    d.events.clear_watcher_if_gen(generation);
                    return;
                }
                Err(err) => {
                    eprintln!("linux-desktop-mcp: window event watcher failed to start: {err:#}");
                    d.events.clear_watcher_if_gen(generation);
                    return;
                }
            };
            let _guard = AbortOnDrop(Some(backend_handle));
            while let Some(ev) = rx.recv().await {
                d.events.publish_window_event(&ev);
            }
            d.events.clear_watcher_if_gen(generation);
        });
        st.window_watcher = Some((generation, task.abort_handle()));
    }

    fn clear_watcher_if_gen(&self, generation: u64) {
        let mut st = self.lock();
        if st
            .window_watcher
            .as_ref()
            .is_some_and(|(g, _)| *g == generation)
        {
            st.window_watcher = None;
        }
    }

    #[cfg(test)]
    pub fn has_window_watcher(&self) -> bool {
        self.lock().window_watcher.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::{CompositorBackend, WindowEventKind};
    use crate::types::{Rect, WindowInfo};
    use async_trait::async_trait;
    use image::RgbImage;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;
    use tokio::sync::broadcast;

    struct MockEventBackend {
        supports_events: bool,
        windows: Vec<WindowInfo>,
        visible_workspaces: Vec<String>,
        win_tx: broadcast::Sender<WindowEvent>,
    }

    impl MockEventBackend {
        fn new(supports_events: bool) -> (Self, broadcast::Sender<WindowEvent>) {
            let (win_tx, _) = broadcast::channel(256);
            (
                Self {
                    supports_events,
                    windows: vec![
                        WindowInfo {
                            id: "0xuser".into(),
                            class: "kitty".into(),
                            title: "User".into(),
                            workspace: "1".into(),
                            rect: Rect::new(0, 0, 1000, 800),
                            focused: true,
                            pid: Some(100),
                        },
                        WindowInfo {
                            id: "0xagent".into(),
                            class: "gtk4_app.py".into(),
                            title: "Form".into(),
                            workspace: "9".into(),
                            rect: Rect::new(0, 0, 800, 600),
                            focused: false,
                            pid: Some(200),
                        },
                    ],
                    visible_workspaces: vec!["1".into()],
                    win_tx: win_tx.clone(),
                },
                win_tx,
            )
        }
    }

    #[async_trait]
    impl CompositorBackend for MockEventBackend {
        fn name(&self) -> &'static str {
            "mock-events"
        }
        async fn list_windows(&self) -> anyhow::Result<Vec<WindowInfo>> {
            Ok(self.windows.clone())
        }
        async fn focus_window(&self, _window_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn capture_screen(&self, _region: Option<Rect>) -> anyhow::Result<RgbImage> {
            Ok(RgbImage::new(16, 16))
        }
        async fn desktop_bounds(&self) -> anyhow::Result<Rect> {
            Ok(Rect::new(0, 0, 1920, 1080))
        }
        async fn visible_workspaces(&self) -> anyhow::Result<Option<Vec<String>>> {
            Ok(Some(self.visible_workspaces.clone()))
        }
        fn supports_window_events(&self) -> bool {
            self.supports_events
        }
        async fn subscribe_window_events(
            &self,
            tx: mpsc::UnboundedSender<WindowEvent>,
        ) -> anyhow::Result<Option<JoinHandle<()>>> {
            if !self.supports_events {
                return Ok(None);
            }
            let mut rx = self.win_tx.subscribe();
            let handle = tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            if tx.send(ev).is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
            Ok(Some(handle))
        }
    }

    async fn connect_daemon_socket(
        daemon: &Arc<SharedDaemon>,
        label: &str,
    ) -> (
        std::path::PathBuf,
        std::path::PathBuf,
        tokio::task::JoinHandle<anyhow::Result<()>>,
    ) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ldm-events-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("d.sock");
        let d = Arc::clone(daemon);
        let s = sock.clone();
        let serve = tokio::spawn(async move { d.run_unix_socket(&s).await });
        for _ in 0..100 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        (dir, sock, serve)
    }

    async fn read_json_line(rd: &mut BufReader<tokio::net::unix::OwnedReadHalf>) -> Value {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(3), rd.read_line(&mut line))
            .await
            .expect("timed out reading JSON line")
            .expect("read error");
        assert!(!line.is_empty(), "unexpected EOF");
        serde_json::from_str(&line).expect("valid JSON")
    }

    #[tokio::test]
    async fn channel_drops_oldest_and_emits_dropped_summary_before_recent_events() {
        let ch = SessionEventChannel::new(3);
        for i in 1..=5 {
            ch.push(event_notification(json!({"topic": "test", "seq": i})));
        }
        // Events 1 and 2 were dropped; 3, 4, 5 remain.
        let first = ch.next().await.unwrap();
        assert_eq!(first["method"], EVENT_METHOD);
        assert_eq!(first["params"]["type"], "events.dropped");
        assert_eq!(first["params"]["count"], 2);

        for expected in 3..=5 {
            let ev = ch.next().await.unwrap();
            assert_eq!(ev["params"]["seq"], expected);
        }
    }

    #[tokio::test]
    async fn channel_close_wakes_waiter_and_returns_none() {
        let ch = Arc::new(SessionEventChannel::new(4));
        let c2 = Arc::clone(&ch);
        let waiter = tokio::spawn(async move { c2.next().await });
        tokio::task::yield_now().await;
        ch.close();
        assert!(waiter.await.unwrap().is_none());
    }

    #[tokio::test]
    async fn subscribe_unsubscribe_round_trip_and_unknown_topics_dropped() {
        let (backend, _win_tx) = MockEventBackend::new(true);
        let dir = std::env::temp_dir().join(format!("ldm-sub-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        let mut session = super::super::ClientSession::new(Arc::clone(&daemon), "test");

        // Handshake advertises events: true.
        let init = session
            .handle_request(json!({"jsonrpc":"2.0","id":1,"method":"initialize"}))
            .await
            .unwrap();
        assert_eq!(init["result"]["capabilities"]["desktop"]["events"], true);

        // Subscribe with unknown topic -> dropped from result; watcher started for window.
        let sub = session
            .handle_request(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "desktop/subscribe",
                "params": {"topics": ["window", "nope", "screen", "overlay"]}
            }))
            .await
            .unwrap();
        assert_eq!(
            sub["result"]["topics"],
            json!(["overlay", "screen", "window"])
        );
        assert!(daemon.events.has_window_watcher());

        // Unsubscribe window -> stops watcher, keeps overlay and screen.
        let unsub1 = session
            .handle_request(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "desktop/unsubscribe",
                "params": {"topics": ["window", "unknown"]}
            }))
            .await
            .unwrap();
        assert_eq!(unsub1["result"]["topics"], json!(["overlay", "screen"]));
        assert!(!daemon.events.has_window_watcher());

        // Unsubscribe remaining topics.
        let unsub2 = session
            .handle_request(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "desktop/unsubscribe",
                "params": {"topics": ["screen", "overlay"]}
            }))
            .await
            .unwrap();
        assert_eq!(unsub2["result"]["topics"], json!([]));

        // Invalid params -> -32602.
        let bad = session
            .handle_request(json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "desktop/subscribe",
                "params": {"topics": [123]}
            }))
            .await
            .unwrap();
        assert_eq!(bad["error"]["code"], -32602);

        // Backend without window events omits "window" from subscribed topics.
        let (no_win_backend, _) = MockEventBackend::new(false);
        let d2 = SharedDaemon::with_state_dir(Box::new(no_win_backend), false, dir.join("s2"));
        let mut s2 = super::super::ClientSession::new(Arc::clone(&d2), "test2");
        let sub2 = s2
            .handle_request(json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "desktop/subscribe",
                "params": {"topics": ["window", "screen"]}
            }))
            .await
            .unwrap();
        assert_eq!(sub2["result"]["topics"], json!(["screen"]));
        assert!(!d2.events.has_window_watcher());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn socket_delivers_window_and_owner_scoped_screen_events() {
        let (backend, win_tx) = MockEventBackend::new(true);
        let state_dir =
            std::env::temp_dir().join(format!("ldm-ev-sock-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state_dir);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, state_dir.clone());
        let (dir, sock, serve) = connect_daemon_socket(&daemon, "win-screen").await;

        // Client A subscribes to both window and screen.
        let s_a = UnixStream::connect(&sock).await.unwrap();
        let (rd_a, mut wr_a) = s_a.into_split();
        let mut rd_a = BufReader::new(rd_a);
        wr_a.write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"desktop/subscribe\",\"params\":{\"topics\":[\"window\",\"screen\"]}}\n",
        )
        .await
        .unwrap();
        let r_a = read_json_line(&mut rd_a).await;
        assert_eq!(r_a["result"]["topics"], json!(["screen", "window"]));

        // Client B subscribes to screen only (must NOT see window events or Client A's screen requests).
        let s_b = UnixStream::connect(&sock).await.unwrap();
        let (rd_b, mut wr_b) = s_b.into_split();
        let mut rd_b = BufReader::new(rd_b);
        wr_b.write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"desktop/subscribe\",\"params\":{\"topics\":[\"screen\"]}}\n",
        )
        .await
        .unwrap();
        let r_b = read_json_line(&mut rd_b).await;
        assert_eq!(r_b["result"]["topics"], json!(["screen"]));

        // Give the window watcher task a moment to attach to the broadcast channel.
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Emit open / focus / close window events on workspace 9.
        for kind in [
            WindowEventKind::Opened,
            WindowEventKind::Focused,
            WindowEventKind::Closed,
        ] {
            let _ = win_tx.send(WindowEvent {
                kind,
                window_id: "0x999".into(),
                class: "gtk3_app.py".into(),
                title: "Orders".into(),
                workspace: "9".into(),
            });
        }
        for expected_type in ["window.opened", "window.focused", "window.closed"] {
            let ev = read_json_line(&mut rd_a).await;
            assert!(ev.get("id").is_none());
            assert_eq!(ev["method"], EVENT_METHOD);
            assert_eq!(ev["params"]["topic"], "window");
            assert_eq!(ev["params"]["type"], expected_type);
            assert_eq!(ev["params"]["window_id"], "0x999");
            assert_eq!(ev["params"]["workspace"], "9");
        }

        // Client A submits a screen request on hidden window 0xagent, then denies it.
        wr_a.write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"desktop_request_screen\",\"arguments\":{\"window_id\":\"0xagent\",\"reason\":\"click check box\",\"steps\":[{\"tool\":\"desktop_press\",\"args\":{\"x\":100,\"y\":100}}]}}}\n",
        )
        .await
        .unwrap();

        // Read both the JSON-RPC response (id=2) and the "pending" screen.request notification
        // (they may arrive in either order because notifications interleave with responses).
        let mut got_resp = false;
        let mut got_pending = false;
        let mut req_id = String::new();
        for _ in 0..2 {
            let msg = read_json_line(&mut rd_a).await;
            if msg.get("id") == Some(&json!(2)) {
                got_resp = true;
                let txt = msg["result"]["content"][0]["text"].as_str().unwrap();
                let parsed: Value = serde_json::from_str(txt).unwrap();
                req_id = parsed["request_id"].as_str().unwrap().to_string();
                assert_eq!(parsed["status"], "pending");
            } else {
                got_pending = true;
                assert_eq!(msg["method"], EVENT_METHOD);
                assert_eq!(msg["params"]["topic"], "screen");
                assert_eq!(msg["params"]["type"], "screen.request");
                assert_eq!(msg["params"]["status"], "pending");
                assert_eq!(msg["params"]["window_id"], "0xagent");
            }
        }
        assert!(got_resp && got_pending);

        // User denies the request -> Client A immediately receives the denied notification!
        daemon
            .screen_requests
            .decide(&daemon, &req_id, false)
            .unwrap();
        let denied_ev = read_json_line(&mut rd_a).await;
        assert_eq!(denied_ev["method"], EVENT_METHOD);
        assert_eq!(denied_ev["params"]["topic"], "screen");
        assert_eq!(denied_ev["params"]["type"], "screen.request");
        assert_eq!(denied_ev["params"]["request_id"], req_id);
        assert_eq!(denied_ev["params"]["status"], "denied");

        // Verify Client B received NOTHING (owner-scoped screen events + unsubscribed from window).
        wr_b.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        let pong_b = read_json_line(&mut rd_b).await;
        assert_eq!(pong_b["id"], 9);

        drop(wr_a);
        drop(rd_a);
        drop(wr_b);
        drop(rd_b);
        serve.abort();
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn slow_reader_never_blocks_daemon_and_receives_events_dropped() {
        let (backend, _win_tx) = MockEventBackend::new(true);
        let state_dir =
            std::env::temp_dir().join(format!("ldm-ev-slow-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state_dir);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, state_dir.clone());
        let (dir, sock, serve) = connect_daemon_socket(&daemon, "slow-reader").await;

        // Slow client subscribes to "window" and NEVER reads after the subscribe reply.
        let slow = UnixStream::connect(&sock).await.unwrap();
        let (slow_rd, mut slow_wr) = slow.into_split();
        let mut slow_rd = BufReader::new(slow_rd);
        slow_wr
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"desktop/subscribe\",\"params\":{\"topics\":[\"window\"]}}\n",
            )
            .await
            .unwrap();
        let sub_slow = read_json_line(&mut slow_rd).await;
        assert_eq!(sub_slow["result"]["topics"], json!(["window"]));

        // Healthy client also subscribes to "window".
        let fast = UnixStream::connect(&sock).await.unwrap();
        let (fast_rd, mut fast_wr) = fast.into_split();
        let mut fast_rd = BufReader::new(fast_rd);
        fast_wr
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"desktop/subscribe\",\"params\":{\"topics\":[\"window\"]}}\n",
            )
            .await
            .unwrap();
        let sub_fast = read_json_line(&mut fast_rd).await;
        assert_eq!(sub_fast["result"]["topics"], json!(["window"]));

        // Blast enough large events to overflow both the kernel Unix socket send buffer (~212 KB)
        // and the 64-item per-session queue for the slow reader while fast reader drains.
        let big_title = "X".repeat(1024);
        let total_events = 600usize;
        let fast_drain = tokio::spawn(async move {
            let mut got_last = false;
            let mut count = 0usize;
            for _ in 0..total_events + 10 {
                let msg = read_json_line(&mut fast_rd).await;
                count += 1;
                if msg["params"]["window_id"] == format!("0x{total_events}") {
                    got_last = true;
                    break;
                }
            }
            (count, got_last, fast_rd)
        });

        let publish_start = std::time::Instant::now();
        for i in 1..=total_events {
            daemon.events.publish_window_event(&WindowEvent {
                kind: WindowEventKind::Focused,
                window_id: format!("0x{i}"),
                class: "stress".into(),
                title: big_title.clone(),
                workspace: "9".into(),
            });
            if i % 32 == 0 {
                tokio::task::yield_now().await;
            }
        }
        // Publishing 600 KB of events must never block on the unread slow socket.
        assert!(
            publish_start.elapsed() < Duration::from_secs(2),
            "publish blocked: {:?}",
            publish_start.elapsed()
        );

        // Healthy client receives the final event right away AND still responds to ping.
        let (_count, got_last, mut fast_rd) =
            tokio::time::timeout(Duration::from_secs(3), fast_drain)
                .await
                .expect("fast reader timed out")
                .unwrap();
        assert!(got_last, "fast reader did not receive the final event");

        fast_wr
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":42,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        let pong = read_json_line(&mut fast_rd).await;
        assert_eq!(pong["id"], 42);

        // Now the slow reader finally catches up and reads: it must see `events.dropped` and the
        // latest event (`0x600`).
        let mut saw_dropped = false;
        let mut saw_last = false;
        for _ in 0..total_events + 10 {
            let msg = read_json_line(&mut slow_rd).await;
            if msg["params"]["type"] == "events.dropped" {
                assert!(msg["params"]["count"].as_u64().unwrap_or(0) > 0);
                saw_dropped = true;
            }
            if msg["params"]["window_id"] == format!("0x{total_events}") {
                saw_last = true;
                break;
            }
        }
        assert!(saw_dropped, "slow reader never received events.dropped");
        assert!(saw_last, "slow reader did not catch up to latest event");

        drop(slow_wr);
        drop(slow_rd);
        drop(fast_wr);
        drop(fast_rd);
        serve.abort();
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn window_activity_listener_shares_and_tears_down_window_watcher() {
        let (backend, win_tx) = MockEventBackend::new(true);
        let state_dir =
            std::env::temp_dir().join(format!("ldm-ev-act-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state_dir);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, state_dir.clone());
        assert!(!daemon.events.has_window_watcher());

        let (tx, mut rx) = mpsc::channel(8);
        let guard = daemon
            .events
            .add_window_activity_listener(&daemon, tx)
            .expect("mock backend supports window events");
        assert!(daemon.events.has_window_watcher());
        tokio::time::sleep(Duration::from_millis(20)).await;

        let _ = win_tx.send(WindowEvent {
            kind: WindowEventKind::Focused,
            window_id: "0x1".into(),
            class: "app".into(),
            title: "t".into(),
            workspace: "9".into(),
        });
        tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("activity listener did not receive window event")
            .expect("channel closed");

        drop(guard);
        assert!(!daemon.events.has_window_watcher());
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&state_dir);
    }
}
