//! Daemon-side companion canvas manager (`overlay_*` tools) talking to the single
//! `linux-desktop-mcp overlay` renderer over `<state_dir>/overlay.sock` (`0600`, `SO_PEERCRED`).
//!
//! Enforces per-session ownership, item/text/TTL limits, lock-screen hide/restore, TTL expiry,
//! `wait: true` synchronous choice waiting (without holding `input_lock`), and `[Stop]` panic-stop
//! activation directly inside the daemon.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Cursor, Read as _};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::{ImageEncoder, ImageFormat, ImageReader, Limits};
use rustix::fs::{Mode, OFlags};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::AbortHandle;

use super::{SharedDaemon, read_bounded_line_with_partial_timeout};
use crate::activity;
use crate::overlay::protocol::{
    CANVAS_PROTOCOL_VERSION, CanvasCommand, CanvasEvent, CanvasItemKind, CanvasItemSpec,
    MAX_CANVAS_LINE_BYTES,
};
use crate::session_lock::LockState;

/// Hard cap on simultaneous canvas items per MCP client session.
pub const MAX_ITEMS_PER_SESSION: usize = 16;
/// Maximum byte/char length for an explicit item `id`.
pub const MAX_ID_CHARS: usize = 64;
/// Maximum character length for `overlay_bubble` / `overlay_text` body text.
pub const MAX_TEXT_CHARS: usize = 2000;
/// Maximum number of choice buttons on a single bubble.
pub const MAX_CHOICES: usize = 6;
/// Maximum character length per choice label.
pub const MAX_CHOICE_CHARS: usize = 48;
/// Default unpinned item TTL (8 s, `docs/PROTOCOL.md` §4.3).
pub const DEFAULT_TTL_MS: u64 = 8_000;
/// Hard maximum unpinned item TTL (10 min, `docs/PROTOCOL.md` §4.3).
pub const MAX_TTL_MS: u64 = 600_000;
/// Default `wait: true` timeout (15 s, `docs/PROTOCOL.md` §4.3).
pub const DEFAULT_WAIT_TIMEOUT_MS: u64 = 15_000;
/// Hard maximum `wait: true` timeout (2 min, `docs/PROTOCOL.md` §4.3).
pub const MAX_WAIT_TIMEOUT_MS: u64 = 120_000;
/// Hard maximum `overlay_image` file size (20 MiB, `docs/PROTOCOL.md` §4.3).
pub const MAX_IMAGE_FILE_BYTES: usize = 20 * 1024 * 1024;
/// Maximum decoded image dimension (guards against decompression bombs).
pub const MAX_IMAGE_DECODE_DIM: u32 = 8192;
/// Maximum decoded image allocation (64 MiB).
pub const MAX_IMAGE_DECODE_ALLOC: u64 = 64 * 1024 * 1024;
/// Maximum display dimensions for `overlay_image` cards.
pub const DEFAULT_IMAGE_MAX_W: u32 = 480;
pub const DEFAULT_IMAGE_MAX_H: u32 = 480;
pub const HARD_IMAGE_MAX_W: u32 = 1280;
pub const HARD_IMAGE_MAX_H: u32 = 1024;
/// Maximum character length for draw labels / image captions.
pub const MAX_CAPTION_CHARS: usize = 200;
pub const MAX_LABEL_CHARS: usize = 120;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(150);
const HELLO_TIMEOUT: Duration = Duration::from_millis(250);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(250);
const OUTBOUND_QUEUE_CAP: usize = 256;

/// Outcome waking a `wait: true` `overlay_bubble` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitOutcome {
    Choice(String),
    Dismissed,
    Stopped,
    Expired,
    Cleared,
    Disconnected,
}

struct ActiveItem {
    session_id: u64,
    id: String,
    expires_at: Option<tokio::time::Instant>,
    waiter: Option<oneshot::Sender<WaitOutcome>>,
    spec: CanvasItemSpec,
}

struct ConnHandle {
    generation: u64,
    tx: mpsc::Sender<CanvasCommand>,
    reader_abort: AbortHandle,
    writer_abort: AbortHandle,
}

#[derive(Default)]
struct CanvasState {
    conn: Option<ConnHandle>,
    conn_gen: u64,
    items: HashMap<String, ActiveItem>,
    next_id: u64,
    hidden_for_lock: bool,
    supervisor_running: bool,
    supervisor_abort: Option<AbortHandle>,
}

impl CanvasState {
    fn is_connected(&self) -> bool {
        self.conn.as_ref().is_some_and(|c| !c.tx.is_closed())
    }

    fn send_cmd(&self, cmd: CanvasCommand) -> bool {
        let Some(conn) = &self.conn else {
            return false;
        };
        conn.tx.try_send(cmd).is_ok()
    }

    fn count_for_session(&self, session_id: u64) -> usize {
        self.items
            .values()
            .filter(|i| i.session_id == session_id)
            .count()
    }

    fn next_expiry(&self) -> Option<tokio::time::Instant> {
        self.items.values().filter_map(|i| i.expires_at).min()
    }

    fn alloc_id(&mut self, prefix: &str) -> String {
        loop {
            self.next_id = self.next_id.wrapping_add(1).max(1);
            let candidate = format!("{prefix}{}", self.next_id);
            if !self.items.contains_key(&candidate) {
                return candidate;
            }
        }
    }

    /// Expire items whose `expires_at <= now`. Returns `(session_id, id)` pairs to emit
    /// `overlay.expired` for; sends `Remove` commands to the renderer and wakes any waiters.
    fn expire_due(&mut self, now: tokio::time::Instant) -> Vec<(u64, String)> {
        let due_ids: Vec<String> = self
            .items
            .iter()
            .filter(|(_, v)| v.expires_at.is_some_and(|t| t <= now))
            .map(|(k, _)| k.clone())
            .collect();
        let mut expired = Vec::with_capacity(due_ids.len());
        for id in due_ids {
            if let Some(mut item) = self.items.remove(&id) {
                if let Some(w) = item.waiter.take() {
                    let _ = w.send(WaitOutcome::Expired);
                }
                let _ = self.send_cmd(CanvasCommand::Remove {
                    session_id: item.session_id,
                    id: item.id.clone(),
                });
                expired.push((item.session_id, item.id));
            }
        }
        expired
    }
}

/// Daemon-wide companion canvas coordinator shared across all client sessions.
pub struct CanvasManager {
    state: Mutex<CanvasState>,
    connect_lock: tokio::sync::Mutex<()>,
    supervisor_notify: Arc<Notify>,
}

impl Default for CanvasManager {
    fn default() -> Self {
        Self::new()
    }
}

impl CanvasManager {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(CanvasState::default()),
            connect_lock: tokio::sync::Mutex::new(()),
            supervisor_notify: Arc::new(Notify::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CanvasState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a renderer is currently connected (without performing I/O).
    pub fn is_connected(&self) -> bool {
        self.lock().is_connected()
    }

    /// Return `true` only when a renderer is actually connected over `<state_dir>/overlay.sock`.
    /// Lazily connects and performs the `Hello`/`HelloOk` handshake (with `SO_PEERCRED` same-UID
    /// check) if not yet connected.
    pub async fn ensure_connected(&self, daemon: &Arc<SharedDaemon>) -> bool {
        if self.is_connected() {
            return true;
        }
        let _guard = self.connect_lock.lock().await;
        if self.is_connected() {
            return true;
        }
        let sock_path = activity::overlay_socket_path(daemon.activity.dir());
        let Ok(Ok(stream)) =
            tokio::time::timeout(CONNECT_TIMEOUT, UnixStream::connect(&sock_path)).await
        else {
            return false;
        };

        // Defense-in-depth: verify the renderer process also belongs to our UID.
        let expected_uid = activity::current_uid();
        match stream.peer_cred() {
            Ok(cred) if cred.uid() == expected_uid => {}
            _ => return false,
        }

        let (rd, mut wr) = stream.into_split();
        let mut reader = BufReader::new(rd);
        let hello = CanvasCommand::Hello {
            pid: std::process::id(),
        };
        let Ok(mut payload) = serde_json::to_vec(&hello) else {
            return false;
        };
        payload.push(b'\n');
        if !matches!(
            tokio::time::timeout(HELLO_TIMEOUT, wr.write_all(&payload)).await,
            Ok(Ok(()))
        ) {
            return false;
        }

        let mut buf = Vec::with_capacity(256);
        let ack = tokio::time::timeout(
            HELLO_TIMEOUT,
            read_bounded_line_with_partial_timeout(
                &mut reader,
                &mut buf,
                MAX_CANVAS_LINE_BYTES,
                Some(HELLO_TIMEOUT),
            ),
        )
        .await;
        let Ok(Ok(Some(line))) = ack else {
            return false;
        };
        match serde_json::from_str::<CanvasEvent>(line.trim()) {
            Ok(CanvasEvent::HelloOk {
                version: CANVAS_PROTOCOL_VERSION,
            }) => {}
            _ => return false,
        }

        let (tx, mut rx) = mpsc::channel::<CanvasCommand>(OUTBOUND_QUEUE_CAP);
        let generation = {
            let mut st = self.lock();
            st.conn_gen = st.conn_gen.wrapping_add(1).max(1);
            st.conn_gen
        };

        let d_write = Arc::clone(daemon);
        let writer_task = tokio::spawn(async move {
            let mut out_buf = Vec::with_capacity(512);
            while let Some(cmd) = rx.recv().await {
                out_buf.clear();
                if serde_json::to_writer(&mut out_buf, &cmd).is_err() {
                    continue;
                }
                out_buf.push(b'\n');
                if !matches!(
                    tokio::time::timeout(WRITE_TIMEOUT, wr.write_all(&out_buf)).await,
                    Ok(Ok(()))
                ) {
                    break;
                }
            }
            let _ = wr.shutdown().await;
            d_write.canvas.on_disconnect(generation);
        });

        let d_read = Arc::clone(daemon);
        let reader_task = tokio::spawn(async move {
            let mut line_buf = Vec::with_capacity(512);
            while let Ok(Some(line)) = read_bounded_line_with_partial_timeout(
                &mut reader,
                &mut line_buf,
                MAX_CANVAS_LINE_BYTES,
                None,
            )
            .await
            {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(ev) = serde_json::from_str::<CanvasEvent>(trimmed) {
                    d_read.canvas.handle_renderer_event(&d_read, ev);
                }
            }
            d_read.canvas.on_disconnect(generation);
        });

        let mut st = self.lock();
        if let Some(old) = st.conn.replace(ConnHandle {
            generation,
            tx,
            reader_abort: reader_task.abort_handle(),
            writer_abort: writer_task.abort_handle(),
        }) {
            old.reader_abort.abort();
            old.writer_abort.abort();
        }
        true
    }

    fn on_disconnect(&self, generation: u64) {
        let mut st = self.lock();
        if !st.conn.as_ref().is_some_and(|c| c.generation == generation) {
            return;
        }
        if let Some(conn) = st.conn.take() {
            conn.reader_abort.abort();
            conn.writer_abort.abort();
        }
        st.hidden_for_lock = false;
        for (_, mut item) in st.items.drain() {
            if let Some(w) = item.waiter.take() {
                let _ = w.send(WaitOutcome::Disconnected);
            }
        }
    }

    /// Process an interactive event arriving from the overlay renderer over `overlay.sock`.
    ///
    /// Security invariant: canvas `Choice` and `Dismissed` events NEVER reach
    /// `ScreenRequestManager`. Only `[Stop]` invokes the daemon's panic-stop path (which
    /// *denies* pending screen requests, never approves).
    pub(crate) fn handle_renderer_event(&self, daemon: &Arc<SharedDaemon>, ev: CanvasEvent) {
        match ev {
            CanvasEvent::HelloOk { .. } => {}
            CanvasEvent::Choice {
                session_id,
                id,
                choice,
            } => {
                let matched = {
                    let mut st = self.lock();
                    match st.items.get(&id) {
                        Some(item) if item.session_id == session_id => {
                            let mut removed = st.items.remove(&id).expect("checked above");
                            if let Some(w) = removed.waiter.take() {
                                let _ = w.send(WaitOutcome::Choice(choice.clone()));
                            }
                            let _ = st.send_cmd(CanvasCommand::Remove {
                                session_id,
                                id: id.clone(),
                            });
                            true
                        }
                        _ => false,
                    }
                };
                if matched {
                    daemon
                        .events
                        .publish_overlay_choice(session_id, &id, &choice);
                }
            }
            CanvasEvent::Dismissed { session_id, id } => {
                let matched = {
                    let mut st = self.lock();
                    match st.items.get(&id) {
                        Some(item) if item.session_id == session_id => {
                            let mut removed = st.items.remove(&id).expect("checked above");
                            if let Some(w) = removed.waiter.take() {
                                let _ = w.send(WaitOutcome::Dismissed);
                            }
                            let _ = st.send_cmd(CanvasCommand::Remove {
                                session_id,
                                id: id.clone(),
                            });
                            true
                        }
                        _ => false,
                    }
                };
                if matched {
                    daemon.events.publish_overlay_dismissed(session_id, &id);
                }
            }
            CanvasEvent::Stop { session_id, id } => {
                // Engage the exact same daemon-side panic stop as `linux-desktop-mcp stop`,
                // independent of whether any client handles the event.
                if let Err(err) = activity::engage_stop(daemon.activity.dir()) {
                    eprintln!("linux-desktop-mcp: canvas [Stop] failed to engage STOP: {err:#}");
                }
                daemon.screen_requests.deny_all_for_stop(daemon);
                {
                    let mut st = self.lock();
                    if st
                        .items
                        .get(&id)
                        .is_some_and(|i| i.session_id == session_id)
                    {
                        let mut removed = st.items.remove(&id).expect("checked above");
                        if let Some(w) = removed.waiter.take() {
                            let _ = w.send(WaitOutcome::Stopped);
                        }
                        let _ = st.send_cmd(CanvasCommand::Remove {
                            session_id,
                            id: id.clone(),
                        });
                    }
                }
                daemon.events.publish_overlay_stop(&id);
            }
        }
    }

    /// Synchronize the renderer's locked/hidden state and prune any expired items before unlock.
    pub fn sync_lock_state(&self, daemon: &SharedDaemon, locked: bool) {
        let expired = {
            let mut st = self.lock();
            if st.hidden_for_lock == locked {
                return;
            }
            let expired = if !locked {
                st.expire_due(tokio::time::Instant::now())
            } else {
                Vec::new()
            };
            st.hidden_for_lock = locked;
            let _ = st.send_cmd(CanvasCommand::SetLocked { locked });
            expired
        };
        for (sid, id) in expired {
            daemon.events.publish_overlay_expired(sid, &id);
        }
    }

    /// Upsert a canvas item owned by `session_id`. Enforces ownership and per-session limits.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert(
        &self,
        daemon: &Arc<SharedDaemon>,
        session_id: u64,
        explicit_id: Option<&str>,
        auto_prefix: &str,
        kind: CanvasItemKind,
        ttl_ms: Option<u64>,
        wait: bool,
    ) -> Result<(String, Option<oneshot::Receiver<WaitOutcome>>)> {
        if let Some(id) = explicit_id {
            validate_id(id)?;
        }

        let (id, rx, expired, start_sup) = {
            let mut st = self.lock();
            let now = tokio::time::Instant::now();
            let expired = st.expire_due(now);
            if !st.is_connected() {
                drop(st);
                for (sid, eid) in expired {
                    daemon.events.publish_overlay_expired(sid, &eid);
                }
                bail!("Overlay renderer disconnected");
            }

            let id = match explicit_id {
                Some(raw) => {
                    if let Some(existing) = st.items.get(raw)
                        && existing.session_id != session_id
                    {
                        drop(st);
                        for (sid, eid) in expired {
                            daemon.events.publish_overlay_expired(sid, &eid);
                        }
                        bail!("Canvas item `{raw}` belongs to another session");
                    }
                    raw.to_string()
                }
                None => st.alloc_id(auto_prefix),
            };

            let is_new = !st.items.contains_key(&id);
            if is_new && st.count_for_session(session_id) >= MAX_ITEMS_PER_SESSION {
                drop(st);
                for (sid, eid) in expired {
                    daemon.events.publish_overlay_expired(sid, &eid);
                }
                bail!(
                    "Canvas item limit reached (max {MAX_ITEMS_PER_SESSION} items per session); clear an existing item first"
                );
            }

            let (waiter_tx, waiter_rx) = if wait {
                let (tx, rx) = oneshot::channel();
                (Some(tx), Some(rx))
            } else {
                (None, None)
            };

            let spec = CanvasItemSpec {
                session_id,
                id: id.clone(),
                kind,
            };
            let expires_at = ttl_ms.map(|ms| now + Duration::from_millis(ms));

            if let Some(existing) = st.items.get_mut(&id) {
                existing.spec = spec.clone();
                existing.expires_at = expires_at;
                if let Some(tx) = waiter_tx
                    && let Some(prev) = existing.waiter.replace(tx)
                {
                    let _ = prev.send(WaitOutcome::Cleared);
                }
            } else {
                st.items.insert(
                    id.clone(),
                    ActiveItem {
                        session_id,
                        id: id.clone(),
                        expires_at,
                        waiter: waiter_tx,
                        spec: spec.clone(),
                    },
                );
            }

            if !st.send_cmd(CanvasCommand::Upsert { item: spec }) {
                st.items.remove(&id);
                drop(st);
                for (sid, eid) in expired {
                    daemon.events.publish_overlay_expired(sid, &eid);
                }
                bail!("Overlay renderer queue full or disconnected");
            }

            let start_sup = !st.supervisor_running;
            if start_sup {
                st.supervisor_running = true;
            }
            (id, waiter_rx, expired, start_sup)
        };

        for (sid, eid) in expired {
            daemon.events.publish_overlay_expired(sid, &eid);
        }
        if start_sup {
            self.spawn_supervisor(Arc::clone(daemon));
        } else {
            self.supervisor_notify.notify_one();
        }
        Ok((id, rx))
    }

    /// Block a `wait: true` bubble call until a choice click, dismissal, stop, expiry, or timeout.
    /// Does NOT hold `input_lock`.
    pub async fn wait_for_choice(
        &self,
        daemon: &SharedDaemon,
        session_id: u64,
        id: &str,
        rx: oneshot::Receiver<WaitOutcome>,
        timeout_ms: u64,
    ) -> Value {
        let sleep = tokio::time::sleep(Duration::from_millis(timeout_ms));
        tokio::pin!(sleep);
        let outcome = tokio::select! {
            res = rx => match res {
                Ok(out) => Some(out),
                Err(_) => Some(WaitOutcome::Cleared),
            },
            () = &mut sleep => None,
        };
        match outcome {
            Some(WaitOutcome::Choice(choice)) => json!({
                "id": id,
                "choice": choice,
                "timed_out": false
            }),
            Some(WaitOutcome::Expired) => json!({
                "id": id,
                "choice": Value::Null,
                "timed_out": true
            }),
            Some(
                WaitOutcome::Dismissed
                | WaitOutcome::Stopped
                | WaitOutcome::Cleared
                | WaitOutcome::Disconnected,
            ) => json!({
                "id": id,
                "choice": Value::Null,
                "timed_out": false
            }),
            None => {
                // Timed out: remove the waiting bubble so stale choice buttons don't linger.
                let expired = {
                    let mut st = self.lock();
                    if st.items.get(id).is_some_and(|i| i.session_id == session_id) {
                        st.items.remove(id);
                        let _ = st.send_cmd(CanvasCommand::Remove {
                            session_id,
                            id: id.to_string(),
                        });
                        true
                    } else {
                        false
                    }
                };
                if expired {
                    daemon.events.publish_overlay_expired(session_id, id);
                }
                json!({
                    "id": id,
                    "choice": Value::Null,
                    "timed_out": true
                })
            }
        }
    }

    /// Clear one item (`id = Some(...)`) or all items (`id = None`) owned by `session_id`.
    pub fn clear(&self, daemon: &SharedDaemon, session_id: u64, id: Option<&str>) -> Result<usize> {
        let (cleared, expired) = {
            let mut st = self.lock();
            let expired = st.expire_due(tokio::time::Instant::now());
            let cleared = match id {
                Some(target) => {
                    validate_id(target)?;
                    match st.items.get(target) {
                        Some(item) if item.session_id != session_id => {
                            drop(st);
                            for (sid, eid) in expired {
                                daemon.events.publish_overlay_expired(sid, &eid);
                            }
                            bail!("Canvas item `{target}` belongs to another session");
                        }
                        Some(_) => {
                            if let Some(mut item) = st.items.remove(target)
                                && let Some(w) = item.waiter.take()
                            {
                                let _ = w.send(WaitOutcome::Cleared);
                            }
                            let _ = st.send_cmd(CanvasCommand::Remove {
                                session_id,
                                id: target.to_string(),
                            });
                            1
                        }
                        None => 0,
                    }
                }
                None => {
                    let owned_ids: Vec<String> = st
                        .items
                        .iter()
                        .filter(|(_, v)| v.session_id == session_id)
                        .map(|(k, _)| k.clone())
                        .collect();
                    let n = owned_ids.len();
                    for k in owned_ids {
                        if let Some(mut item) = st.items.remove(&k)
                            && let Some(w) = item.waiter.take()
                        {
                            let _ = w.send(WaitOutcome::Cleared);
                        }
                    }
                    let _ = st.send_cmd(CanvasCommand::ClearSession { session_id });
                    n
                }
            };
            (cleared, expired)
        };
        for (sid, eid) in expired {
            daemon.events.publish_overlay_expired(sid, &eid);
        }
        self.supervisor_notify.notify_one();
        Ok(cleared)
    }

    /// Remove all canvas items belonging to a disconnecting session (safe to call from `Drop`).
    pub fn clear_session_on_disconnect(&self, session_id: u64) {
        let mut st = self.lock();
        let owned_ids: Vec<String> = st
            .items
            .iter()
            .filter(|(_, v)| v.session_id == session_id)
            .map(|(k, _)| k.clone())
            .collect();
        if owned_ids.is_empty() {
            return;
        }
        for k in owned_ids {
            if let Some(mut item) = st.items.remove(&k)
                && let Some(w) = item.waiter.take()
            {
                let _ = w.send(WaitOutcome::Cleared);
            }
        }
        let _ = st.send_cmd(CanvasCommand::ClearSession { session_id });
        drop(st);
        self.supervisor_notify.notify_one();
    }

    /// Look up an existing item owned by `session_id` (used for `near_id` lookups and tests).
    pub fn get_owned_spec(&self, session_id: u64, id: &str) -> Option<CanvasItemSpec> {
        let st = self.lock();
        st.items
            .get(id)
            .filter(|i| i.session_id == session_id)
            .map(|i| i.spec.clone())
    }

    #[cfg(test)]
    pub fn active_item_ids(&self) -> Vec<String> {
        let st = self.lock();
        let mut ids: Vec<String> = st.items.keys().cloned().collect();
        ids.sort();
        ids
    }

    #[cfg(test)]
    pub fn is_hidden_for_lock(&self) -> bool {
        self.lock().hidden_for_lock
    }

    /// Abort background tasks and close the renderer connection on daemon shutdown.
    pub fn shutdown(&self) {
        let mut st = self.lock();
        if let Some(abort) = st.supervisor_abort.take() {
            abort.abort();
        }
        st.supervisor_running = false;
        if let Some(conn) = st.conn.take() {
            conn.reader_abort.abort();
            conn.writer_abort.abort();
        }
        for (_, mut item) in st.items.drain() {
            if let Some(w) = item.waiter.take() {
                let _ = w.send(WaitOutcome::Disconnected);
            }
        }
    }

    fn spawn_supervisor(&self, daemon: Arc<SharedDaemon>) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            let mut st = self.lock();
            st.supervisor_running = false;
            return;
        };
        let notify = Arc::clone(&self.supervisor_notify);
        let d = Arc::clone(&daemon);
        let task = handle.spawn(async move {
            loop {
                let locked = d.lock_guard().state().await == LockState::Locked;
                d.canvas.sync_lock_state(&d, locked);

                let (expired, next_wake) = {
                    let mut st = d.canvas.lock();
                    let now = tokio::time::Instant::now();
                    let expired = st.expire_due(now);
                    if st.items.is_empty() || !st.is_connected() {
                        st.supervisor_running = false;
                        st.supervisor_abort = None;
                        (expired, None)
                    } else {
                        let lock_tick = now + LOCK_POLL_INTERVAL;
                        let wake = match st.next_expiry() {
                            Some(exp) if exp < lock_tick => exp,
                            _ => lock_tick,
                        };
                        (expired, Some(wake))
                    }
                };
                for (sid, id) in expired {
                    d.events.publish_overlay_expired(sid, &id);
                }
                let Some(wake_at) = next_wake else {
                    return;
                };
                let notified = notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                tokio::select! {
                    () = notified => {}
                    () = tokio::time::sleep_until(wake_at) => {}
                }
            }
        });
        let mut st = self.lock();
        st.supervisor_abort = Some(task.abort_handle());
    }
}

/// Validate an explicit canvas item `id`.
pub fn validate_id(id: &str) -> Result<()> {
    if id.is_empty() {
        bail!("Canvas item `id` must not be empty");
    }
    if id.chars().count() > MAX_ID_CHARS {
        bail!("Canvas item `id` exceeds maximum length of {MAX_ID_CHARS} characters");
    }
    if id.chars().any(|c| c.is_control()) {
        bail!("Canvas item `id` must not contain control characters");
    }
    Ok(())
}

/// Validate body text for `overlay_bubble` / `overlay_text`.
pub fn validate_text(raw: &str) -> Result<String> {
    if raw.chars().count() > MAX_TEXT_CHARS {
        bail!("Text exceeds maximum length of {MAX_TEXT_CHARS} characters");
    }
    // Strip non-whitespace control characters (keep '\n' and '\t').
    let cleaned: String = raw
        .chars()
        .filter(|&c| !c.is_control() || c == '\n' || c == '\t')
        .collect();
    Ok(cleaned)
}

/// Parse and clamp an optional `ttl_ms` argument (`1..=MAX_TTL_MS`).
pub fn parse_ttl_ms(args: &Value, default_ms: u64) -> Result<u64> {
    match args.get("ttl_ms") {
        None | Some(Value::Null) => Ok(default_ms.clamp(1, MAX_TTL_MS)),
        Some(v) => {
            let n = v
                .as_i64()
                .ok_or_else(|| anyhow!("`ttl_ms` must be an integer"))?;
            if n <= 0 {
                bail!("`ttl_ms` must be a positive integer");
            }
            Ok((n as u64).min(MAX_TTL_MS))
        }
    }
}

/// Parse and clamp an optional `timeout_ms` argument (`1..=MAX_WAIT_TIMEOUT_MS`).
pub fn parse_timeout_ms(args: &Value) -> Result<u64> {
    match args.get("timeout_ms") {
        None | Some(Value::Null) => Ok(DEFAULT_WAIT_TIMEOUT_MS),
        Some(v) => {
            let n = v
                .as_i64()
                .ok_or_else(|| anyhow!("`timeout_ms` must be an integer"))?;
            if n <= 0 {
                bail!("`timeout_ms` must be a positive integer");
            }
            Ok((n as u64).min(MAX_WAIT_TIMEOUT_MS))
        }
    }
}

/// Parse and validate `choices` array for `overlay_bubble`.
pub fn parse_choices(args: &Value) -> Result<Vec<String>> {
    let Some(val) = args.get("choices").filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let arr = val
        .as_array()
        .ok_or_else(|| anyhow!("`choices` must be an array of strings"))?;
    if arr.len() > MAX_CHOICES {
        bail!("Too many choices (max {MAX_CHOICES})");
    }
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let s = item
            .as_str()
            .ok_or_else(|| anyhow!("choice {} must be a string", i + 1))?;
        let trimmed = s.trim();
        if trimmed.is_empty() {
            bail!("choice {} must not be empty", i + 1);
        }
        if trimmed.chars().count() > MAX_CHOICE_CHARS {
            bail!(
                "choice {} exceeds maximum length of {MAX_CHOICE_CHARS} characters",
                i + 1
            );
        }
        if trimmed.chars().any(|c| c.is_control()) {
            bail!("choice {} must not contain control characters", i + 1);
        }
        out.push(trimmed.to_string());
    }
    Ok(out)
}

/// Sanitized, downscaled PNG payload produced by [`load_validated_image`].
/// Never returned to the MCP client; sent only to the local overlay renderer over `overlay.sock`.
#[derive(Debug, Clone)]
pub struct ValidatedImage {
    pub png_base64: String,
    pub width: u32,
    pub height: u32,
}

/// Open `path` with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, `fstat` the open descriptor to ensure
/// it is a regular file ≤ 20 MiB (rejecting symlinks, FIFOs, devices, sockets, and directories),
/// decode as PNG or JPEG with strict dimension and memory limits, and downscale to fit
/// `(max_width, max_height)`.
pub fn load_validated_image(
    path: &Path,
    max_width: u32,
    max_height: u32,
) -> Result<ValidatedImage> {
    if path.as_os_str().is_empty() {
        bail!("overlay_image: `path` must not be empty");
    }
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::LOOP) => {
            bail!(
                "overlay_image: symlinks are not allowed ({})",
                path.display()
            );
        }
        Err(err) => {
            bail!("overlay_image: cannot open {}: {err}", path.display());
        }
    };
    let file = File::from(fd);
    let meta = file
        .metadata()
        .with_context(|| format!("overlay_image: fstat failed for {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!(
            "overlay_image: {} must be a regular file (FIFOs, devices, sockets, and directories are refused)",
            path.display()
        );
    }
    let file_len = meta.len();
    if file_len == 0 {
        bail!("overlay_image: {} is empty", path.display());
    }
    if file_len > MAX_IMAGE_FILE_BYTES as u64 {
        bail!(
            "overlay_image: file exceeds {} MiB limit ({file_len} bytes)",
            MAX_IMAGE_FILE_BYTES / (1024 * 1024)
        );
    }

    let mut bytes = Vec::with_capacity((file_len as usize).min(1024 * 1024));
    file.take((MAX_IMAGE_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .with_context(|| format!("overlay_image: failed reading {}", path.display()))?;
    if bytes.is_empty() {
        bail!("overlay_image: {} is empty", path.display());
    }
    if bytes.len() > MAX_IMAGE_FILE_BYTES {
        bail!(
            "overlay_image: file exceeds {} MiB limit",
            MAX_IMAGE_FILE_BYTES / (1024 * 1024)
        );
    }

    let mut reader = ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .context("overlay_image: failed inspecting image header")?;
    match reader.format() {
        Some(ImageFormat::Png | ImageFormat::Jpeg) => {}
        other => {
            bail!(
                "overlay_image: unsupported image format ({other:?}); only PNG and JPEG are allowed"
            );
        }
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DECODE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DECODE_DIM);
    limits.max_alloc = Some(MAX_IMAGE_DECODE_ALLOC);
    reader.limits(limits);

    let decoded = reader
        .decode()
        .context("overlay_image: failed decoding PNG/JPEG within size limits")?;
    let max_w = max_width.clamp(32, HARD_IMAGE_MAX_W);
    let max_h = max_height.clamp(32, HARD_IMAGE_MAX_H);
    let resized = if decoded.width() > max_w || decoded.height() > max_h {
        decoded.resize(max_w, max_h, image::imageops::FilterType::Triangle)
    } else {
        decoded
    };
    let rgba = resized.to_rgba8();
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 {
        bail!("overlay_image: decoded image has zero dimensions");
    }

    let mut png_out = Vec::new();
    let enc =
        PngEncoder::new_with_quality(&mut png_out, CompressionType::Fast, PngFilterType::NoFilter);
    enc.write_image(rgba.as_raw(), w, h, image::ExtendedColorType::Rgba8)
        .context("overlay_image: failed encoding sanitized PNG")?;

    Ok(ValidatedImage {
        png_base64: BASE64.encode(&png_out),
        width: w,
        height: h,
    })
}

/// Validate an optional single-line label or caption string.
pub fn validate_short_text(raw: &str, max_chars: usize, field: &str) -> Result<String> {
    if raw.chars().count() > max_chars {
        bail!("`{field}` exceeds maximum length of {max_chars} characters");
    }
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    Ok(cleaned.trim().to_string())
}

/// Parse an `overlay_draw` color (named or `#RRGGBB`), rejecting WP1's reserved amber/orange
/// screen-request hues.
pub fn parse_draw_color(raw: Option<&str>) -> Result<[u8; 3]> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok([0x38, 0xBD, 0xF8]); // sky/cyan default
    };
    let lower = s.to_ascii_lowercase();
    if lower == "amber" || lower == "orange" {
        bail!(
            "`color` `{s}` is reserved for screen-request prompts; use cyan, blue, indigo, teal, green, purple, pink, red, or white"
        );
    }
    let rgb = match lower.as_str() {
        "cyan" | "sky" => [0x38, 0xBD, 0xF8],
        "blue" => [0x60, 0xA5, 0xFA],
        "indigo" => [0x81, 0x8C, 0xF8],
        "teal" => [0x2D, 0xD4, 0xBF],
        "green" | "emerald" => [0x34, 0xD3, 0x99],
        "purple" | "violet" => [0xA7, 0x8B, 0xFA],
        "pink" | "rose" => [0xF4, 0x72, 0xB6],
        "red" => [0xF8, 0x71, 0x71],
        "white" => [0xF8, 0xFA, 0xFC],
        "slate" | "gray" | "grey" => [0x94, 0xA3, 0xB8],
        hex if hex.starts_with('#') && hex.len() == 7 => {
            let r = u8::from_str_radix(&hex[1..3], 16)
                .map_err(|_| anyhow!("Invalid hex color `{s}`"))?;
            let g = u8::from_str_radix(&hex[3..5], 16)
                .map_err(|_| anyhow!("Invalid hex color `{s}`"))?;
            let b = u8::from_str_radix(&hex[5..7], 16)
                .map_err(|_| anyhow!("Invalid hex color `{s}`"))?;
            if r >= 180 && (75..=195).contains(&g) && b <= 65 {
                bail!(
                    "`color` `{s}` is in the amber/orange band reserved for screen-request prompts"
                );
            }
            [r, g, b]
        }
        _ => bail!(
            "Invalid `color` `{s}`: expected a named color (cyan, blue, green, purple, red, white) or #RRGGBB"
        ),
    };
    Ok(rgb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::CompositorBackend;
    use crate::mcp::ClientSession;
    use crate::mcp::events::EVENT_METHOD;
    use crate::mcp::screen_request::RequestStatus;
    use crate::overlay::protocol::{BubbleStatus, CanvasAnchor, CanvasItemKind};
    use crate::session_lock::{LockProbe, LockState, SessionLockGuard};
    use crate::types::{Rect, WindowInfo};
    use async_trait::async_trait;
    use image::RgbImage;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    struct DummyCanvasBackend {
        windows: Vec<WindowInfo>,
        visible: Vec<String>,
    }

    impl DummyCanvasBackend {
        fn new() -> Self {
            Self {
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
                visible: vec!["1".into()],
            }
        }
    }

    #[async_trait]
    impl CompositorBackend for DummyCanvasBackend {
        fn name(&self) -> &'static str {
            "mock-canvas"
        }
        async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
            Ok(self.windows.clone())
        }
        async fn focus_window(&self, _window_id: &str) -> Result<()> {
            Ok(())
        }
        async fn capture_screen(&self, _region: Option<Rect>) -> Result<RgbImage> {
            Ok(RgbImage::new(16, 16))
        }
        async fn desktop_bounds(&self) -> Result<Rect> {
            Ok(Rect::new(0, 0, 1920, 1080))
        }
        async fn visible_workspaces(&self) -> Result<Option<Vec<String>>> {
            Ok(Some(self.visible.clone()))
        }
    }

    struct ToggleLockProbe(AtomicU8);

    impl ToggleLockProbe {
        fn new(locked: bool) -> Self {
            Self(AtomicU8::new(u8::from(locked)))
        }
        fn set_locked(&self, locked: bool) {
            self.0.store(u8::from(locked), Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl LockProbe for ToggleLockProbe {
        async fn probe(&self) -> LockState {
            if self.0.load(Ordering::SeqCst) == 1 {
                LockState::Locked
            } else {
                LockState::Unlocked
            }
        }
    }

    struct MockOverlayRenderer {
        cmd_rx: mpsc::UnboundedReceiver<CanvasCommand>,
        ev_tx: mpsc::UnboundedSender<CanvasEvent>,
        abort: AbortHandle,
        sock_path: PathBuf,
    }

    impl MockOverlayRenderer {
        async fn start(state_dir: &std::path::Path) -> Self {
            activity::ensure_dir(state_dir).unwrap();
            let sock_path = activity::overlay_socket_path(state_dir);
            let _ = std::fs::remove_file(&sock_path);
            let listener = UnixListener::bind(&sock_path).unwrap();
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<CanvasCommand>();
            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<CanvasEvent>();
            let task = tokio::spawn(async move {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (rd, mut wr) = stream.into_split();
                let mut reader = BufReader::new(rd);
                let mut line = String::new();
                loop {
                    tokio::select! {
                        res = reader.read_line(&mut line) => {
                            match res {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    let trimmed = line.trim();
                                    if let Ok(cmd) = serde_json::from_str::<CanvasCommand>(trimmed) {
                                        if matches!(cmd, CanvasCommand::Hello { .. }) {
                                            let mut ack = serde_json::to_vec(&CanvasEvent::HelloOk {
                                                version: CANVAS_PROTOCOL_VERSION,
                                            }).unwrap();
                                            ack.push(b'\n');
                                            if wr.write_all(&ack).await.is_err() {
                                                break;
                                            }
                                        } else {
                                            let _ = cmd_tx.send(cmd);
                                        }
                                    }
                                    line.clear();
                                }
                            }
                        }
                        ev = ev_rx.recv() => {
                            let Some(ev) = ev else { break };
                            let mut bytes = serde_json::to_vec(&ev).unwrap();
                            bytes.push(b'\n');
                            if wr.write_all(&bytes).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
            Self {
                cmd_rx,
                ev_tx,
                abort: task.abort_handle(),
                sock_path,
            }
        }

        async fn next_cmd(&mut self) -> CanvasCommand {
            tokio::time::timeout(Duration::from_secs(2), self.cmd_rx.recv())
                .await
                .expect("timed out waiting for CanvasCommand")
                .expect("renderer command channel closed")
        }

        fn send_event(&self, ev: CanvasEvent) {
            self.ev_tx.send(ev).unwrap();
        }

        fn stop(self) {
            self.abort.abort();
            let _ = std::fs::remove_file(&self.sock_path);
        }
    }

    impl Drop for MockOverlayRenderer {
        fn drop(&mut self) {
            self.abort.abort();
            let _ = std::fs::remove_file(&self.sock_path);
        }
    }

    fn fresh_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("ldm-canvas-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    async fn call_tool(session: &mut ClientSession, name: &str, arguments: Value) -> (bool, Value) {
        let resp = session
            .handle_request(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": name, "arguments": arguments }
            }))
            .await
            .unwrap();
        let is_err = resp["result"]["isError"].as_bool().unwrap_or(false);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let val =
            serde_json::from_str::<Value>(text).unwrap_or_else(|_| Value::String(text.into()));
        (is_err, val)
    }

    #[tokio::test]
    async fn capability_reflects_live_renderer_connection() {
        let dir = fresh_dir("cap");
        let daemon =
            SharedDaemon::with_state_dir(Box::new(DummyCanvasBackend::new()), false, dir.clone());
        let mut s = ClientSession::new(Arc::clone(&daemon), "c");

        // Without a renderer listening on overlay.sock -> overlayCanvas: false, calls return supported:false.
        let init1 = s
            .handle_request(json!({"jsonrpc":"2.0","id":1,"method":"initialize"}))
            .await
            .unwrap();
        assert_eq!(
            init1["result"]["capabilities"]["desktop"]["overlayCanvas"],
            false
        );
        let (err, res) = call_tool(&mut s, "overlay_bubble", json!({"text": "hi"})).await;
        assert!(!err);
        assert_eq!(res, json!({"supported": false}));
        let (err, res) = call_tool(&mut s, "overlay_clear", json!({})).await;
        assert!(!err);
        assert_eq!(res, json!({"supported": false}));

        // Start mock renderer -> overlayCanvas becomes true.
        let renderer = MockOverlayRenderer::start(&dir).await;
        let init2 = s
            .handle_request(json!({"jsonrpc":"2.0","id":2,"method":"initialize"}))
            .await
            .unwrap();
        assert_eq!(
            init2["result"]["capabilities"]["desktop"]["overlayCanvas"],
            true
        );

        // Stop renderer -> disconnect detected, capability returns to false.
        renderer.stop();
        for _ in 0..40 {
            if !daemon.canvas.is_connected() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let init3 = s
            .handle_request(json!({"jsonrpc":"2.0","id":3,"method":"initialize"}))
            .await
            .unwrap();
        assert_eq!(
            init3["result"]["capabilities"]["desktop"]["overlayCanvas"],
            false
        );

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ownership_two_sessions_and_disconnect_cleanup() {
        let dir = fresh_dir("own");
        let mut renderer = MockOverlayRenderer::start(&dir).await;
        let daemon =
            SharedDaemon::with_state_dir(Box::new(DummyCanvasBackend::new()), false, dir.clone());
        let mut s_a = ClientSession::new(Arc::clone(&daemon), "a");
        let mut s_b = ClientSession::new(Arc::clone(&daemon), "b");

        // Session A creates "shared-id".
        let (err, res) = call_tool(
            &mut s_a,
            "overlay_bubble",
            json!({"id": "shared-id", "text": "from A"}),
        )
        .await;
        assert!(!err, "{res}");
        assert_eq!(res["id"], "shared-id");
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::Upsert { .. }
        ));

        // Session B cannot overwrite or clear Session A's item.
        let (err, res) = call_tool(
            &mut s_b,
            "overlay_bubble",
            json!({"id": "shared-id", "text": "hijack"}),
        )
        .await;
        assert!(err);
        assert!(res.as_str().unwrap().contains("another session"));

        let (err, res) = call_tool(&mut s_b, "overlay_clear", json!({"id": "shared-id"})).await;
        assert!(err);
        assert!(res.as_str().unwrap().contains("another session"));

        // Session B creates its own item and clears all of B's items -> A's item stays alive.
        let (err, res_b) = call_tool(&mut s_b, "overlay_bubble", json!({"text": "from B"})).await;
        assert!(!err);
        let b_id = res_b["id"].as_str().unwrap().to_string();
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::Upsert { .. }
        ));

        let (err, cleared) = call_tool(&mut s_b, "overlay_clear", json!({})).await;
        assert!(!err);
        assert_eq!(cleared["cleared"], 1);
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::ClearSession { session_id } if session_id == s_b.session_id()
        ));
        assert_eq!(
            daemon.canvas.active_item_ids(),
            vec!["shared-id".to_string()]
        );
        assert_ne!(b_id, "shared-id");

        // Re-create one item for B, then drop Session A -> only A's items vanish.
        let (err, res_b2) = call_tool(&mut s_b, "overlay_bubble", json!({"text": "B stays"})).await;
        assert!(!err);
        let b2_id = res_b2["id"].as_str().unwrap().to_string();
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::Upsert { .. }
        ));

        let a_sid = s_a.session_id();
        drop(s_a);
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::ClearSession { session_id } if session_id == a_sid
        ));
        assert_eq!(daemon.canvas.active_item_ids(), vec![b2_id]);

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn item_limits_text_limits_and_streaming_replace() {
        let dir = fresh_dir("limits");
        let mut renderer = MockOverlayRenderer::start(&dir).await;
        let daemon =
            SharedDaemon::with_state_dir(Box::new(DummyCanvasBackend::new()), false, dir.clone());
        let mut s = ClientSession::new(Arc::clone(&daemon), "c");

        // Create MAX_ITEMS_PER_SESSION items.
        for i in 0..MAX_ITEMS_PER_SESSION {
            let (err, res) = call_tool(
                &mut s,
                "overlay_bubble",
                json!({"id": format!("i{i}"), "text": "ok"}),
            )
            .await;
            assert!(!err, "item {i}: {res}");
            let _ = renderer.next_cmd().await;
        }
        // 17th distinct item is refused.
        let (err, res) = call_tool(&mut s, "overlay_bubble", json!({"text": "too many"})).await;
        assert!(err);
        assert!(res.as_str().unwrap().contains("limit"));

        // Streaming replace on an existing item succeeds without consuming another slot.
        for chunk in ["part 1", "part 1 + part 2", "final text"] {
            let (err, res) = call_tool(
                &mut s,
                "overlay_bubble",
                json!({
                    "id": "i0",
                    "text": chunk,
                    "streaming": true,
                    "status": "speaking"
                }),
            )
            .await;
            assert!(!err, "{res}");
            match renderer.next_cmd().await {
                CanvasCommand::Upsert { item } => {
                    assert_eq!(item.id, "i0");
                    let CanvasItemKind::Bubble(b) = item.kind else {
                        panic!("expected Bubble, got {:?}", item.kind);
                    };
                    assert_eq!(b.text, chunk);
                    assert!(b.streaming);
                    assert_eq!(b.status, Some(BubbleStatus::Speaking));
                }
                other => panic!("unexpected cmd: {other:?}"),
            }
        }
        assert_eq!(daemon.canvas.active_item_ids().len(), MAX_ITEMS_PER_SESSION);

        // Oversized text and too many choices are refused; huge ttl_ms is clamped to MAX_TTL_MS.
        let huge = "x".repeat(MAX_TEXT_CHARS + 1);
        let (err, _) = call_tool(&mut s, "overlay_bubble", json!({"id": "i0", "text": huge})).await;
        assert!(err);
        let (err, _) = call_tool(
            &mut s,
            "overlay_bubble",
            json!({"id": "i0", "text": "ok", "choices": ["1","2","3","4","5","6","7"]}),
        )
        .await;
        assert!(err);
        let (err, res) = call_tool(
            &mut s,
            "overlay_bubble",
            json!({"id": "i0", "text": "clamped", "ttl_ms": 999_999_999}),
        )
        .await;
        assert!(!err);
        assert_eq!(res["ttl_ms"], MAX_TTL_MS);

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ttl_expiry_removes_item_and_notifies_owner_only() {
        let dir = fresh_dir("ttl");
        let mut renderer = MockOverlayRenderer::start(&dir).await;
        let daemon =
            SharedDaemon::with_state_dir(Box::new(DummyCanvasBackend::new()), false, dir.clone());
        let mut s_a = ClientSession::new(Arc::clone(&daemon), "a");
        let mut s_b = ClientSession::new(Arc::clone(&daemon), "b");

        // Both sessions subscribe to "overlay".
        let _ = s_a
            .handle_request(json!({"jsonrpc":"2.0","id":1,"method":"desktop/subscribe","params":{"topics":["overlay"]}}))
            .await;
        let _ = s_b
            .handle_request(json!({"jsonrpc":"2.0","id":1,"method":"desktop/subscribe","params":{"topics":["overlay"]}}))
            .await;

        let (err, _) = call_tool(
            &mut s_a,
            "overlay_bubble",
            json!({"id": "ephemeral", "text": "bye soon", "ttl_ms": 80}),
        )
        .await;
        assert!(!err);
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::Upsert { .. }
        ));

        // Wait for expiry: renderer gets Remove and owner A gets overlay.expired.
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::Remove { ref id, .. } if id == "ephemeral"
        ));
        assert!(daemon.canvas.active_item_ids().is_empty());

        let ev_a = tokio::time::timeout(
            Duration::from_secs(1),
            s_a.event_channel.as_ref().unwrap().next(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(ev_a["method"], EVENT_METHOD);
        assert_eq!(ev_a["params"]["topic"], "overlay");
        assert_eq!(ev_a["params"]["type"], "overlay.expired");
        assert_eq!(ev_a["params"]["id"], "ephemeral");

        // Non-owner session B must NOT receive A's overlay.expired.
        let b_res = tokio::time::timeout(
            Duration::from_millis(80),
            s_b.event_channel.as_ref().unwrap().next(),
        )
        .await;
        assert!(b_res.is_err());

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wait_true_handles_choice_dismissal_timeout_and_stop() {
        let dir = fresh_dir("wait");
        let mut renderer = MockOverlayRenderer::start(&dir).await;
        let daemon =
            SharedDaemon::with_state_dir(Box::new(DummyCanvasBackend::new()), false, dir.clone());
        let mut s_a = ClientSession::new(Arc::clone(&daemon), "a");
        let mut s_b = ClientSession::new(Arc::clone(&daemon), "b");

        let _ = s_a
            .handle_request(json!({"jsonrpc":"2.0","id":1,"method":"desktop/subscribe","params":{"topics":["overlay"]}}))
            .await;
        let _ = s_b
            .handle_request(json!({"jsonrpc":"2.0","id":1,"method":"desktop/subscribe","params":{"topics":["overlay"]}}))
            .await;
        let sid_a = s_a.session_id();

        // 1. Choice click -> returns chosen label + owner-only overlay.choice event.
        let ev_tx = renderer.ev_tx.clone();
        let waiter = tokio::spawn(async move {
            call_tool(
                &mut s_a,
                "overlay_bubble",
                json!({
                    "id": "c1",
                    "text": "Proceed?",
                    "choices": ["Approve", "Cancel"],
                    "wait": true,
                    "timeout_ms": 5000
                }),
            )
            .await
            .1
        });
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::Upsert { .. }
        ));
        // Verify waiting bubble does NOT hold input_lock!
        assert!(daemon.input_lock.try_write().is_ok());

        ev_tx
            .send(CanvasEvent::Choice {
                session_id: sid_a,
                id: "c1".into(),
                choice: "Approve".into(),
            })
            .unwrap();
        let res = waiter.await.unwrap();
        assert_eq!(
            res,
            json!({"id": "c1", "choice": "Approve", "timed_out": false})
        );
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::Remove { .. }
        ));

        // Non-owner B did not receive A's choice event.
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                s_b.event_channel.as_ref().unwrap().next()
            )
            .await
            .is_err()
        );

        // 2. Dismissal -> returns choice: null, timed_out: false + owner-only overlay.dismissed.
        let mut s_c = ClientSession::new(Arc::clone(&daemon), "c");
        let _ = s_c
            .handle_request(json!({"jsonrpc":"2.0","id":1,"method":"desktop/subscribe","params":{"topics":["overlay"]}}))
            .await;
        let sid_c = s_c.session_id();
        let ev_ch_c = Arc::clone(s_c.event_channel.as_ref().unwrap());
        let waiter_dismiss = tokio::spawn(async move {
            let res = call_tool(
                &mut s_c,
                "overlay_bubble",
                json!({"id": "c2", "text": "Dismiss me", "choices": ["Yes"], "wait": true, "timeout_ms": 5000}),
            )
            .await
            .1;
            (res, s_c)
        });
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::Upsert { .. }
        ));
        renderer.send_event(CanvasEvent::Dismissed {
            session_id: sid_c,
            id: "c2".into(),
        });
        let (dismiss_res, _keep_s_c) = waiter_dismiss.await.unwrap();
        assert_eq!(
            dismiss_res,
            json!({"id": "c2", "choice": null, "timed_out": false})
        );
        let ev = tokio::time::timeout(Duration::from_secs(1), ev_ch_c.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev["params"]["type"], "overlay.dismissed");
        assert_eq!(ev["params"]["id"], "c2");
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::Remove { .. }
        ));

        // 3. Timeout -> returns choice: null, timed_out: true.
        let mut s_t = ClientSession::new(Arc::clone(&daemon), "t");
        let (err, res_to) = call_tool(
            &mut s_t,
            "overlay_bubble",
            json!({"id": "c3", "text": "Too slow", "choices": ["Ok"], "wait": true, "timeout_ms": 60}),
        )
        .await;
        assert!(!err);
        assert_eq!(
            res_to,
            json!({"id": "c3", "choice": null, "timed_out": true})
        );
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::Upsert { .. }
        ));
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::Remove { .. }
        ));

        // 4. [Stop] -> engages panic STOP inside the daemon itself + broadcasts overlay.stop to all subscribed sessions.
        let mut s_stop = ClientSession::new(Arc::clone(&daemon), "stop-owner");
        let sid_stop = s_stop.session_id();
        let waiter_stop = tokio::spawn(async move {
            call_tool(
                &mut s_stop,
                "overlay_bubble",
                json!({"id": "c4", "text": "Running...", "show_stop": true, "wait": true, "timeout_ms": 5000}),
            )
            .await
            .1
        });
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::Upsert { .. }
        ));
        assert!(!activity::stop_active(&dir));
        renderer.send_event(CanvasEvent::Stop {
            session_id: sid_stop,
            id: "c4".into(),
        });
        assert_eq!(
            waiter_stop.await.unwrap(),
            json!({"id": "c4", "choice": null, "timed_out": false})
        );
        // STOP file created inside daemon without client action!
        assert!(activity::stop_active(&dir));
        // Session B (subscribed to "overlay") receives broadcast overlay.stop.
        let ev_b = tokio::time::timeout(
            Duration::from_secs(1),
            s_b.event_channel.as_ref().unwrap().next(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(ev_b["params"]["type"], "overlay.stop");
        assert_eq!(ev_b["params"]["id"], "c4");

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn lock_refuses_calls_hides_items_and_restores_non_expired_on_unlock() {
        let dir = fresh_dir("lock");
        let mut renderer = MockOverlayRenderer::start(&dir).await;
        let daemon =
            SharedDaemon::with_state_dir(Box::new(DummyCanvasBackend::new()), false, dir.clone());
        let probe = Arc::new(ToggleLockProbe::new(false));
        daemon.set_lock_guard(SessionLockGuard::with_probe(probe.clone(), Duration::ZERO));
        let mut s = ClientSession::new(Arc::clone(&daemon), "c");

        // Create one short-TTL item (600 ms, so a busy machine still locks first) and one long-TTL item (30 s).
        let (err, _) = call_tool(
            &mut s,
            "overlay_bubble",
            json!({"id": "short", "text": "expires while locked", "ttl_ms": 600}),
        )
        .await;
        assert!(!err);
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::Upsert { .. }
        ));

        let (err, _) = call_tool(
            &mut s,
            "overlay_bubble",
            json!({"id": "long", "text": "survives unlock", "ttl_ms": 30_000}),
        )
        .await;
        assert!(!err);
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::Upsert { .. }
        ));

        // Lock screen -> new overlay_* call refused with frozen prefix, and renderer told SetLocked(true).
        probe.set_locked(true);
        let (err, res) = call_tool(&mut s, "overlay_bubble", json!({"text": "while locked"})).await;
        assert!(err);
        assert!(
            res.as_str()
                .unwrap()
                .contains("Input blocked: session is locked"),
            "unexpected lock error: {res}"
        );
        assert!(daemon.canvas.is_hidden_for_lock());
        assert_eq!(
            renderer.next_cmd().await,
            CanvasCommand::SetLocked { locked: true }
        );

        // Wait past short's TTL while locked -> short expires and sends Remove.
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::Remove { ref id, .. } if id == "short"
        ));
        assert_eq!(daemon.canvas.active_item_ids(), vec!["long".to_string()]);

        // Unlock screen -> supervisor (or next call) restores remaining items via SetLocked(false).
        probe.set_locked(false);
        assert_eq!(
            renderer.next_cmd().await,
            CanvasCommand::SetLocked { locked: false }
        );
        assert!(!daemon.canvas.is_hidden_for_lock());
        assert_eq!(daemon.canvas.active_item_ids(), vec!["long".to_string()]);

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bubble_choice_cannot_approve_or_deny_pending_screen_request() {
        let dir = fresh_dir("no-spoof");
        let mut renderer = MockOverlayRenderer::start(&dir).await;
        let daemon =
            SharedDaemon::with_state_dir(Box::new(DummyCanvasBackend::new()), false, dir.clone());
        let mut s = ClientSession::new(Arc::clone(&daemon), "agent");

        // 1. Create a real pending WP1 screen request on hidden window 0xagent.
        let (err, req_res) = call_tool(
            &mut s,
            "desktop_request_screen",
            json!({
                "window_id": "0xagent",
                "reason": "tick checkbox",
                "steps": [{"tool": "desktop_press", "args": {"x": 100, "y": 100}}]
            }),
        )
        .await;
        assert!(!err, "{req_res}");
        let req_id = req_res["request_id"].as_str().unwrap().to_string();
        assert_eq!(req_res["status"], "pending");

        // 2. Create a canvas bubble with the SAME id as the screen request and "Allow"/"Deny" choices.
        let sid = s.session_id();
        let req_id_clone = req_id.clone();
        let waiter = tokio::spawn(async move {
            let res = call_tool(
                &mut s,
                "overlay_bubble",
                json!({
                    "id": req_id_clone,
                    "text": "AGENT WAITING FOR YOUR SCREEN",
                    "choices": ["Allow", "Deny"],
                    "wait": true,
                    "timeout_ms": 5000
                }),
            )
            .await
            .1;
            (res, s)
        });
        assert!(matches!(
            renderer.next_cmd().await,
            CanvasCommand::Upsert { .. }
        ));

        // 3. Simulate clicking "Allow" on the canvas bubble.
        renderer.send_event(CanvasEvent::Choice {
            session_id: sid,
            id: req_id.clone(),
            choice: "Allow".into(),
        });
        let (bubble_res, _keep_s) = waiter.await.unwrap();
        assert_eq!(bubble_res["choice"], "Allow");

        // 4. Security invariant: ScreenRequestManager's pending request is STILL Pending!
        let snap = daemon.screen_requests.get_snapshot(&req_id).unwrap();
        assert_eq!(snap.status, RequestStatus::Pending);

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn guards_follow_protocol_section_3_1_table() {
        let dir = fresh_dir("guards");
        let mut renderer = MockOverlayRenderer::start(&dir).await;
        // Start daemon in --read-only mode with --allow-workspace 9 AND panic STOP active!
        let daemon =
            SharedDaemon::with_state_dir(Box::new(DummyCanvasBackend::new()), true, dir.clone());
        daemon.set_allowed_workspaces(vec!["9".into()]);
        activity::engage_stop(&dir).unwrap();

        let mut s = ClientSession::new(Arc::clone(&daemon), "ro");

        // overlay_bubble and overlay_clear MUST be allowed in --read-only, under panic STOP,
        // and even when focused window is on disallowed workspace 1.
        let (err, res) = call_tool(
            &mut s,
            "overlay_bubble",
            json!({"id": "why-stopped", "text": "Stopped because user clicked Stop", "anchor": {"x": 100, "y": 120}}),
        )
        .await;
        assert!(!err, "overlay_bubble must be allowed: {res}");
        match renderer.next_cmd().await {
            CanvasCommand::Upsert { item } => {
                let CanvasItemKind::Bubble(b) = item.kind else {
                    panic!("expected Bubble, got {:?}", item.kind);
                };
                assert_eq!(b.anchor, CanvasAnchor::Point { x: 100, y: 120 });
            }
            other => panic!("unexpected cmd: {other:?}"),
        }

        // In --vision-only mode, element_id anchor is refused while corner/{x,y} stay allowed.
        daemon.set_vision_only(true);
        let (err, res) = call_tool(
            &mut s,
            "overlay_bubble",
            json!({"text": "anchored", "anchor": "e1"}),
        )
        .await;
        assert!(err);
        assert!(res.as_str().unwrap().contains("vision-only"));

        let (err, res) = call_tool(&mut s, "overlay_clear", json!({"id": "why-stopped"})).await;
        assert!(!err, "{res}");
        assert_eq!(res["cleared"], 1);

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn overlay_image_enforces_nofollow_regular_file_size_and_format_limits() {
        let dir = fresh_dir("img-sec");
        activity::ensure_dir(&dir).unwrap();

        // 1. Create a valid PNG and a valid JPEG.
        let png_path = dir.join("sample.png");
        let jpg_path = dir.join("sample.jpg");
        let img = image::RgbImage::from_pixel(640, 320, image::Rgb([0x10, 0x80, 0xE0]));
        img.save_with_format(&png_path, ImageFormat::Png).unwrap();
        img.save_with_format(&jpg_path, ImageFormat::Jpeg).unwrap();

        // Valid PNG downscales preserving aspect ratio (640x320 -> 200x100).
        let ok_png = load_validated_image(&png_path, 200, 200).unwrap();
        assert_eq!((ok_png.width, ok_png.height), (200, 100));
        assert!(!ok_png.png_base64.is_empty());

        // Valid JPEG succeeds.
        let ok_jpg = load_validated_image(&jpg_path, 160, 160).unwrap();
        assert_eq!((ok_jpg.width, ok_jpg.height), (160, 80));

        // 2. Symlink to valid PNG MUST be rejected via O_NOFOLLOW.
        let link_path = dir.join("link.png");
        std::os::unix::fs::symlink(&png_path, &link_path).unwrap();
        let err = load_validated_image(&link_path, 200, 200).unwrap_err();
        assert!(err.to_string().contains("symlink"), "got: {err:#}");

        // 3. FIFO MUST be rejected via O_NONBLOCK + fstat without hanging.
        let fifo_path = dir.join("trap.fifo");
        let mk = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status();
        if mk.is_ok_and(|s| s.success()) {
            let err = load_validated_image(&fifo_path, 200, 200).unwrap_err();
            assert!(err.to_string().contains("regular file"), "got: {err:#}");
        }

        // 4. Device (/dev/null) and directory MUST be rejected.
        let dev_err = load_validated_image(Path::new("/dev/null"), 200, 200).unwrap_err();
        assert!(
            dev_err.to_string().contains("regular file"),
            "got: {dev_err:#}"
        );
        let dir_err = load_validated_image(&dir, 200, 200).unwrap_err();
        assert!(
            dir_err.to_string().contains("regular file"),
            "got: {dir_err:#}"
        );

        // 5. File exceeding 20 MiB MUST be rejected (sparse file: 0 disk blocks).
        let big_path = dir.join("huge.png");
        let f = File::create(&big_path).unwrap();
        f.set_len((MAX_IMAGE_FILE_BYTES + 1) as u64).unwrap();
        drop(f);
        let big_err = load_validated_image(&big_path, 200, 200).unwrap_err();
        assert!(big_err.to_string().contains("20 MiB"), "got: {big_err:#}");

        // 6. Non-PNG/JPEG file MUST be rejected.
        let txt_path = dir.join("not_an_image.png");
        std::fs::write(&txt_path, b"not a png file at all").unwrap();
        let fmt_err = load_validated_image(&txt_path, 200, 200).unwrap_err();
        assert!(
            fmt_err.to_string().contains("PNG and JPEG"),
            "got: {fmt_err:#}"
        );

        // 7. End-to-end tool call never returns image bytes to the MCP client.
        let mut renderer = MockOverlayRenderer::start(&dir).await;
        let daemon =
            SharedDaemon::with_state_dir(Box::new(DummyCanvasBackend::new()), false, dir.clone());
        let mut s = ClientSession::new(Arc::clone(&daemon), "img-client");
        let (is_err, res) = call_tool(
            &mut s,
            "overlay_image",
            json!({
                "id": "pic1",
                "path": png_path.to_str().unwrap(),
                "x": 120,
                "y": 140,
                "max_width": 200,
                "max_height": 200,
                "caption": "Architecture",
                "pinned": true
            }),
        )
        .await;
        assert!(!is_err, "{res}");
        assert_eq!(res["id"], "pic1");
        assert_eq!(res["width"], 200);
        assert_eq!(res["height"], 100);
        assert_eq!(res["pinned"], true);
        let raw_reply = res.to_string();
        assert!(!raw_reply.contains("png_base64"));
        assert!(!raw_reply.contains("iVBOR"));

        match renderer.next_cmd().await {
            CanvasCommand::Upsert { item } => {
                assert_eq!(item.id, "pic1");
                match item.kind {
                    CanvasItemKind::Image(spec) => {
                        assert_eq!((spec.image_width, spec.image_height), (200, 100));
                        assert_eq!(spec.caption.as_deref(), Some("Architecture"));
                        assert!(spec.pinned);
                    }
                    other => panic!("expected Image, got {other:?}"),
                }
            }
            other => panic!("expected Upsert, got {other:?}"),
        }

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn overlay_text_and_draw_cover_pinned_near_id_shapes_and_color_guards() {
        use crate::overlay::protocol::{AnchorSide, DrawShape};

        let dir = fresh_dir("text-draw");
        let mut renderer = MockOverlayRenderer::start(&dir).await;
        let daemon =
            SharedDaemon::with_state_dir(Box::new(DummyCanvasBackend::new()), false, dir.clone());
        let mut s = ClientSession::new(Arc::clone(&daemon), "draw-client");

        // 1. overlay_draw: point, box, circle, arrow.
        let (err, res) = call_tool(
            &mut s,
            "overlay_draw",
            json!({"id": "b1", "kind": "box", "x": 100, "y": 120, "width": 200, "height": 80, "label": "Target", "color": "teal"}),
        )
        .await;
        assert!(!err, "{res}");
        match renderer.next_cmd().await {
            CanvasCommand::Upsert { item } => match item.kind {
                CanvasItemKind::Draw(d) => {
                    assert_eq!(
                        d.shape,
                        DrawShape::Box {
                            x: 100,
                            y: 120,
                            width: 200,
                            height: 80
                        }
                    );
                    assert_eq!(d.label.as_deref(), Some("Target"));
                    assert_eq!(d.rgb, [0x2D, 0xD4, 0xBF]);
                }
                other => panic!("expected Draw, got {other:?}"),
            },
            other => panic!("unexpected cmd: {other:?}"),
        }

        // Amber/orange draw colors are rejected to preserve WP1 screen-request distinction.
        for bad in ["amber", "orange", "#F59E0B", "#EA580C"] {
            let (err, res) = call_tool(
                &mut s,
                "overlay_draw",
                json!({"kind": "point", "x": 50, "y": 50, "color": bad}),
            )
            .await;
            assert!(err, "color {bad} must be rejected: {res}");
        }

        // Point, circle, arrow succeed.
        for args in [
            json!({"kind": "point", "x": 200, "y": 210}),
            json!({"kind": "circle", "x": 300, "y": 310, "radius": 35, "color": "#60A5FA"}),
            json!({"kind": "arrow", "x1": 100, "y1": 100, "x2": 220, "y2": 180}),
        ] {
            let (err, res) = call_tool(&mut s, "overlay_draw", args).await;
            assert!(!err, "{res}");
            assert!(matches!(
                renderer.next_cmd().await,
                CanvasCommand::Upsert { .. }
            ));
        }

        // 2. overlay_text anchored near our existing canvas box "b1" on the right, pinned.
        let (err, res) = call_tool(
            &mut s,
            "overlay_text",
            json!({
                "id": "note1",
                "text": "# Summary\n- **Done** `step 1`",
                "near_id": "b1",
                "side": "right",
                "max_width": 300,
                "pinned": true
            }),
        )
        .await;
        assert!(!err, "{res}");
        assert_eq!(res["pinned"], true);
        assert!(res["ttl_ms"].is_null());
        match renderer.next_cmd().await {
            CanvasCommand::Upsert { item } => match item.kind {
                CanvasItemKind::Text(t) => {
                    assert!(t.pinned);
                    assert_eq!(t.max_width, 300);
                    assert_eq!(
                        t.anchor,
                        CanvasAnchor::NearRect {
                            x: 100,
                            y: 120,
                            width: 200,
                            height: 80,
                            side: AnchorSide::Right
                        }
                    );
                }
                other => panic!("expected Text, got {other:?}"),
            },
            other => panic!("unexpected cmd: {other:?}"),
        }

        // 3. In --vision-only mode, overlay_draw(element_id) is refused while coordinates still work.
        daemon.set_vision_only(true);
        let (err, res) = call_tool(
            &mut s,
            "overlay_draw",
            json!({"kind": "box", "element_id": "e1"}),
        )
        .await;
        assert!(err);
        assert!(res.as_str().unwrap().contains("vision-only"));

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
