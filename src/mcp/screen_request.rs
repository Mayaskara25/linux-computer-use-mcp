//! Screen-access requests and short server-driven leases (`desktop_request_screen`).
//!
//! When an agent works on a hidden workspace and hits a step that requires real input
//! (GTK4 check buttons, Qt5 combo boxes, apps without an accessibility tree), it asks
//! the user up front for the specific steps to run. While any request is pending, the
//! daemon refuses all real (`/dev/uinput`) input from every session so no agent can click
//! the Allow button itself. On user approval, the server runs the declared steps in a
//! bounded lease and always restores focus, pointer position, and visible workspace.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader as StdBufReader, Write as _};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::Notify;

use super::{
    ClientSession, InputState, SharedDaemon, ShotTransform, USER_MOVED_THRESHOLD_PX,
    read_bounded_line_with_partial_timeout, remove_stale_socket, windows_matching,
};
use crate::a11y::element_map::ElementMap;
use crate::activity::{self, ActiveLease, PendingPrompt};
use crate::types::WindowInfo;

pub const DEFAULT_LEASE_MAX_MS: u64 = 10_000;
pub const HARD_LEASE_MAX_MS: u64 = 30_000;
pub const MAX_SCREEN_REQUEST_STEPS: usize = 10;
pub const MAX_WAIT_MS: u64 = 30_000;
const MAX_STORED_REQUESTS: usize = 100;
const MAX_REASON_CHARS: usize = 240;
const MAX_APPROVE_LINE_BYTES: usize = 4096;
const FOCUS_VERIFY_ATTEMPTS: usize = 10;
const FOCUS_VERIFY_DELAY: Duration = Duration::from_millis(40);
const STEP_GAP: Duration = Duration::from_millis(50);
/// After the last step, keep the window shown this long at most, ending as soon as the app opens a
/// new window: apps open some windows asynchronously after a click and drop them if they lose focus
/// first (Firefox's file picker never appeared when the lease restored 0.3 s after the click).
const LEASE_LINGER: Duration = Duration::from_millis(1500);
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(100);

pub const PENDING_REAL_INPUT_BLOCK: &str = "Input blocked: a screen request is waiting for the user (real input is disabled until it is answered, expired, or cancelled; background AT-SPI calls stay allowed)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequestStatus {
    Pending,
    Approved,
    Denied,
    Expired,
    Cancelled,
    Done,
    Aborted,
}

impl RequestStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
            Self::Done => "done",
            Self::Aborted => "aborted",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Denied | Self::Expired | Self::Cancelled | Self::Done | Self::Aborted
        )
    }
}

#[derive(Debug, Clone)]
pub struct StepSpec {
    pub tool: String,
    pub args: Value,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepResult {
    pub step: usize,
    pub tool: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Snapshot of the requesting session needed to run the lease steps asynchronously when the
/// user clicks Allow.
#[derive(Debug, Clone)]
pub struct SessionSeed {
    pub session_id: u64,
    pub client_name: String,
    pub elements: ElementMap,
    pub shown_ids: HashSet<String>,
    pub last_shot: Option<ShotTransform>,
    pub window_id: String,
    pub window_class: String,
    pub window_title: String,
    pub window_workspace: String,
    pub window_pid: Option<i32>,
}

impl SessionSeed {
    pub fn window_label(&self) -> String {
        if self.window_title.is_empty() {
            self.window_class.clone()
        } else {
            let title: String = self.window_title.chars().take(48).collect();
            format!("{} — {title}", self.window_class)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRequestSnapshot {
    pub request_id: String,
    #[serde(skip)]
    pub session_id: u64,
    #[serde(skip)]
    pub window_id: String,
    #[serde(skip)]
    pub window_label: String,
    #[serde(skip)]
    pub reason: String,
    pub status: RequestStatus,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub results: Vec<StepResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aborted_at_step: Option<usize>,
    pub note: String,
}

impl ScreenRequestSnapshot {
    pub fn to_json_value(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("request_id".into(), json!(self.request_id));
        obj.insert("status".into(), json!(self.status));
        if matches!(self.status, RequestStatus::Done | RequestStatus::Aborted)
            || !self.results.is_empty()
        {
            obj.insert("results".into(), json!(self.results));
        }
        if let Some(ms) = self.lease_ms {
            obj.insert("lease_ms".into(), json!(ms));
        }
        if let Some(step) = self.aborted_at_step {
            obj.insert("aborted_at_step".into(), json!(step));
        }
        obj.insert("note".into(), json!(self.note));
        Value::Object(obj)
    }
}

/// Wire payload written by the overlay or notification handler to `approve-<pid>.sock`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalDecision {
    pub request_id: String,
    pub decision: String,
}

/// Only these real-input tools are permitted inside a `desktop_request_screen` lease.
pub fn is_allowed_lease_tool(tool: &str) -> bool {
    matches!(
        tool,
        "desktop_press"
            | "desktop_double_click"
            | "desktop_type"
            | "desktop_hotkey"
            | "desktop_scroll"
            | "desktop_drag"
            // Read-only: wait for the dialog a click opens before typing into it.
            | "desktop_wait_for"
    )
}

/// Sanitize a user-facing reason string (single line, bounded length).
pub fn sanitize_reason(raw: &str) -> String {
    let collapsed = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>();
    let trimmed = collapsed.split_whitespace().collect::<Vec<_>>().join(" ");
    if trimmed.chars().count() <= MAX_REASON_CHARS {
        trimmed
    } else {
        let mut out: String = trimmed.chars().take(MAX_REASON_CHARS).collect();
        out.push('…');
        out
    }
}

/// Short, human-readable description of a lease step shown on the approval prompt.
pub fn summarize_step(tool: &str, args: &Value, elements: &ElementMap) -> String {
    let target_desc = |id_key: &str, tgt_key: &str| -> Option<String> {
        if let Some(id) = args.get(id_key).and_then(Value::as_str) {
            if let Some(el) = elements.get(id) {
                let name: String = el.match_name().chars().take(36).collect();
                return Some(format!(
                    "{} {:?}",
                    crate::a11y::element_map::role_abbrev(&el.role),
                    name
                ));
            }
            return Some(id.to_string());
        }
        if let Some(tgt) = args.get(tgt_key).and_then(Value::as_object) {
            let role = tgt.get("role").and_then(Value::as_str).unwrap_or("");
            let name = tgt.get("name").and_then(Value::as_str).unwrap_or("");
            let short_name: String = name.chars().take(36).collect();
            return Some(if !role.is_empty() && !short_name.is_empty() {
                format!("{role} {short_name:?}")
            } else if !short_name.is_empty() {
                format!("{short_name:?}")
            } else if !role.is_empty() {
                role.to_string()
            } else {
                "target".to_string()
            });
        }
        None
    };

    let point = |xk: &str, yk: &str| -> Option<String> {
        match (
            args.get(xk).and_then(Value::as_i64),
            args.get(yk).and_then(Value::as_i64),
        ) {
            (Some(x), Some(y)) => Some(format!("({x}, {y})")),
            _ => None,
        }
    };

    match tool {
        "desktop_press" | "desktop_double_click" => {
            let verb = if tool == "desktop_double_click" {
                "double-click"
            } else {
                "click"
            };
            let dst = target_desc("element_id", "target")
                .or_else(|| point("x", "y"))
                .unwrap_or_else(|| "target".into());
            match args.get("button").and_then(Value::as_str) {
                Some(b) if b != "left" => format!("{verb} {dst} ({b})"),
                _ => format!("{verb} {dst}"),
            }
        }
        "desktop_type" => {
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            let is_secret = args
                .get("element_id")
                .and_then(Value::as_str)
                .and_then(|id| elements.get(id))
                .is_some_and(|e| e.role == "password text");
            let shown = if is_secret {
                format!("{} hidden chars", text.chars().count())
            } else {
                let s: String = text.chars().take(32).collect();
                format!("{s:?}")
            };
            match target_desc("element_id", "target") {
                Some(dst) => format!("type {shown} into {dst}"),
                None => format!("type {shown}"),
            }
        }
        "desktop_hotkey" => {
            let keys: Vec<&str> = args
                .get("keys")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            format!("hotkey {}", keys.join("+"))
        }
        "desktop_scroll" => {
            let dy = args.get("dy").and_then(Value::as_i64).unwrap_or(0);
            let dst = target_desc("element_id", "target")
                .or_else(|| point("x", "y"))
                .unwrap_or_else(|| "window".into());
            format!("scroll {dy} at {dst}")
        }
        "desktop_drag" => {
            let from = target_desc("from_id", "from_target")
                .or_else(|| point("x1", "y1"))
                .unwrap_or_else(|| "start".into());
            let to = target_desc("to_id", "to_target")
                .or_else(|| point("x2", "y2"))
                .unwrap_or_else(|| "end".into());
            format!("drag {from} -> {to}")
        }
        other => other.trim_start_matches("desktop_").to_string(),
    }
}

/// Validate declared lease steps before queuing a screen request.
pub(super) fn validate_steps(
    steps_val: &Value,
    target_window: &WindowInfo,
    all_windows: &[WindowInfo],
    session: &ClientSession,
) -> Result<Vec<StepSpec>> {
    let arr = steps_val
        .as_array()
        .ok_or_else(|| anyhow!("Missing required array `steps`"))?;
    if arr.is_empty() || arr.len() > MAX_SCREEN_REQUEST_STEPS {
        bail!("`steps` must contain 1-{MAX_SCREEN_REQUEST_STEPS} entries");
    }

    let mut out = Vec::with_capacity(arr.len());
    for (idx, step) in arr.iter().enumerate() {
        let step_num = idx + 1;
        let tool = step
            .get("tool")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("step {step_num}: missing required string `tool`"))?;
        // Accept the short names models often use (`press` for `desktop_press`).
        let full_name;
        let tool = if tool.starts_with("desktop_") {
            tool
        } else {
            full_name = format!("desktop_{tool}");
            full_name.as_str()
        };
        if !is_allowed_lease_tool(tool) {
            bail!(
                "step {step_num}: tool `{tool}` is not allowed in a screen lease (allowed: desktop_press, desktop_double_click, desktop_type, desktop_hotkey, desktop_scroll, desktop_drag, desktop_wait_for)"
            );
        }
        let args = match step.get("args") {
            None | Some(Value::Null) => Value::Object(Default::default()),
            Some(v @ Value::Object(_)) => v.clone(),
            Some(_) => bail!("step {step_num}: `args` must be a JSON object"),
        };

        if args.get("pointer").and_then(Value::as_bool) == Some(false) {
            bail!(
                "step {step_num}: `pointer: false` is background input and does not need a screen request"
            );
        }

        if session.daemon.vision_only() {
            for key in [
                "element_id",
                "target",
                "from_id",
                "to_id",
                "from_target",
                "to_target",
            ] {
                if args.get(key).is_some_and(|v| !v.is_null()) {
                    bail!(
                        "step {step_num}: vision-only mode: `{key}` is not available (use x/y coordinates)"
                    );
                }
            }
        }

        // Refuse any step explicitly aimed at a different window.
        for ptr in [
            "/window_id",
            "/window",
            "/target/window",
            "/from_target/window",
            "/to_target/window",
        ] {
            if let Some(spec) = args
                .pointer(ptr)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let matched = windows_matching(all_windows, spec);
                if matched.is_empty() || matched.iter().any(|w| w.id != target_window.id) {
                    bail!(
                        "step {step_num}: targets window `{spec}`, which is not the requested window `{}` ({})",
                        target_window.class,
                        target_window.id
                    );
                }
            }
        }

        // Element IDs must have been shown to this session and belong to the requested window.
        for id_key in ["element_id", "from_id", "to_id"] {
            if let Some(el_id) = args.get(id_key).and_then(Value::as_str) {
                session.check_shown_id(&args)?;
                if session.elements.get(el_id).is_none() {
                    bail!(
                        "step {step_num}: Unknown element: `{el_id}` is unknown or stale in this session"
                    );
                }
                if session.window_key.as_deref() != Some(target_window.id.as_str()) {
                    bail!(
                        "step {step_num}: `{id_key}` `{el_id}` belongs to a different window than requested `{}` ({}); snapshot that window or use a name `target`",
                        target_window.class,
                        target_window.id
                    );
                }
            }
        }

        // Raw coordinates must land inside the requested window: once the lease has focused it,
        // a point elsewhere would click the bar, the user's windows or anything else on screen.
        for (id_key, x_key, y_key) in [
            ("element_id", "x", "y"),
            ("from_id", "x1", "y1"),
            ("to_id", "x2", "y2"),
        ] {
            if args.get(id_key).is_some_and(|v| !v.is_null())
                || (args.get(x_key).is_none() && args.get(y_key).is_none())
            {
                continue;
            }
            let (x, y) = session
                .resolve_target(&args, id_key, x_key, y_key)
                .map_err(|e| anyhow!("step {step_num}: {e:#}"))?;
            if !target_window.rect.contains(x, y) {
                let r = target_window.rect;
                bail!(
                    "step {step_num}: point ({x}, {y}) is outside the requested window `{}` (x {}..{}, y {}..{} on screen); a lease only acts inside that window",
                    target_window.class,
                    r.x,
                    r.x + r.width as i32,
                    r.y,
                    r.y + r.height as i32
                );
            }
        }

        let summary = summarize_step(tool, &args, &session.elements);
        out.push(StepSpec {
            tool: tool.to_string(),
            args,
            summary,
        });
    }
    Ok(out)
}

struct RequestEntry {
    request_id: String,
    seed: SessionSeed,
    reason: String,
    steps: Vec<StepSpec>,
    created_ms: u64,
    deadline_ms: Option<u64>,
    deadline_at: Option<tokio::time::Instant>,
    status: RequestStatus,
    results: Vec<StepResult>,
    lease_ms: Option<u64>,
    aborted_at_step: Option<usize>,
    note: String,
    journaled: bool,
    notify: Arc<Notify>,
}

impl RequestEntry {
    fn snapshot(&self) -> ScreenRequestSnapshot {
        ScreenRequestSnapshot {
            request_id: self.request_id.clone(),
            session_id: self.seed.session_id,
            window_id: self.seed.window_id.clone(),
            window_label: self.seed.window_label(),
            reason: self.reason.clone(),
            status: self.status,
            results: self.results.clone(),
            lease_ms: self.lease_ms,
            aborted_at_step: self.aborted_at_step,
            note: self.note.clone(),
        }
    }

    fn pending_prompt(&self, daemon_pid: u32) -> PendingPrompt {
        PendingPrompt {
            request_id: self.request_id.clone(),
            reason: self.reason.clone(),
            window_label: self.seed.window_label(),
            steps: self.steps.iter().map(|s| s.summary.clone()).collect(),
            created_ms: self.created_ms,
            deadline_ms: self.deadline_ms,
            daemon_pid,
        }
    }
}

#[derive(Default)]
struct ManagerState {
    next_id: u64,
    requests: HashMap<String, RequestEntry>,
    order: Vec<String>,
    pending_by_session: HashMap<u64, String>,
    active_lease_id: Option<String>,
    lease_cancel: Option<Arc<AtomicBool>>,
    approve_abort: Option<tokio::task::AbortHandle>,
    watcher_running: bool,
}

impl ManagerState {
    fn oldest_pending_prompt(&self, daemon_pid: u32) -> Option<PendingPrompt> {
        if self.active_lease_id.is_some() {
            // Never present a clickable Allow/Deny prompt while a lease is driving the pointer.
            return None;
        }
        self.order
            .iter()
            .filter_map(|id| self.requests.get(id))
            .find(|e| e.status == RequestStatus::Pending)
            .map(|e| e.pending_prompt(daemon_pid))
    }

    fn next_deadline(&self) -> Option<tokio::time::Instant> {
        self.requests
            .values()
            .filter(|e| e.status == RequestStatus::Pending)
            .filter_map(|e| e.deadline_at)
            .min()
    }

    fn has_active_work(&self) -> bool {
        self.active_lease_id.is_some()
            || self
                .requests
                .values()
                .any(|e| e.status == RequestStatus::Pending)
    }

    fn expire_due(&mut self, now: tokio::time::Instant) -> Vec<ScreenRequestSnapshot> {
        let mut expired = Vec::new();
        let due_ids: Vec<String> = self
            .requests
            .values()
            .filter(|e| {
                e.status == RequestStatus::Pending && e.deadline_at.is_some_and(|d| now >= d)
            })
            .map(|e| e.request_id.clone())
            .collect();
        for id in due_ids {
            if let Some(entry) = self.requests.get_mut(&id) {
                entry.status = RequestStatus::Expired;
                entry.note = "not approved in time".to_string();
                let sid = entry.session_id();
                if self.pending_by_session.get(&sid).map(String::as_str) == Some(id.as_str()) {
                    self.pending_by_session.remove(&sid);
                }
                entry.notify.notify_waiters();
                expired.push(entry.snapshot());
            }
        }
        expired
    }

    fn prune_old(&mut self) {
        while self.order.len() > MAX_STORED_REQUESTS {
            let Some(oldest) = self.order.first().cloned() else {
                break;
            };
            let removable = self
                .requests
                .get(&oldest)
                .is_none_or(|e| e.status.is_terminal());
            if !removable {
                break;
            }
            self.order.remove(0);
            self.requests.remove(&oldest);
        }
    }
}

impl RequestEntry {
    fn session_id(&self) -> u64 {
        self.seed.session_id
    }
}

/// Daemon-wide coordinator for screen requests, approval socket, deadlines, and active leases.
pub struct ScreenRequestManager {
    state: Mutex<ManagerState>,
    watcher_notify: Arc<Notify>,
}

impl Default for ScreenRequestManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenRequestManager {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(ManagerState::default()),
            watcher_notify: Arc::new(Notify::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ManagerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn sync_overlay_prompt(&self, daemon: &SharedDaemon, st: &ManagerState) {
        let prompt = st.oldest_pending_prompt(std::process::id());
        daemon.activity.set_pending_prompt(prompt);
    }

    /// True if any request is currently pending user approval (refreshes expired deadlines and
    /// panic stop first).
    pub fn has_pending(&self, daemon: &SharedDaemon) -> bool {
        if activity::stop_active(daemon.activity.dir()) {
            self.deny_all_for_stop(daemon);
            return false;
        }
        let (expired, pending) = {
            let mut st = self.lock();
            let expired = st.expire_due(tokio::time::Instant::now());
            if !expired.is_empty() {
                self.sync_overlay_prompt(daemon, &st);
            }
            let pending = st
                .requests
                .values()
                .any(|e| e.status == RequestStatus::Pending);
            (expired, pending)
        };
        for snap in &expired {
            daemon.events.publish_screen_event(snap);
        }
        pending
    }

    /// Create a new pending screen request (replacing any earlier pending request from the same
    /// session). Starts the `approve-<pid>.sock` listener and supervisor watcher if needed.
    pub fn create_request(
        &self,
        daemon: &Arc<SharedDaemon>,
        seed: SessionSeed,
        reason: String,
        steps: Vec<StepSpec>,
        deadline: Option<Duration>,
    ) -> ScreenRequestSnapshot {
        let now_inst = tokio::time::Instant::now();
        let now_wall = activity::now_ms();
        let deadline_ms = deadline.map(|d| now_wall.saturating_add(d.as_millis() as u64));
        let deadline_at = deadline.map(|d| now_inst + d);

        let (snap, events_to_publish, should_start_listener, should_start_watcher) = {
            let mut st = self.lock();
            let mut to_publish = st.expire_due(now_inst);
            st.next_id += 1;
            let request_id = format!("r{}", st.next_id);

            // One pending request per session: a new one cancels the old one.
            if let Some(old_id) = st.pending_by_session.remove(&seed.session_id)
                && let Some(old) = st.requests.get_mut(&old_id)
                && old.status == RequestStatus::Pending
            {
                old.status = RequestStatus::Cancelled;
                old.note = format!("Replaced by newer screen request {request_id}.");
                old.notify.notify_waiters();
                to_publish.push(old.snapshot());
            }

            let note = match deadline {
                Some(d) => format!(
                    "Waiting for user approval (auto-expires in {} s). Continue background work or poll with request_id.",
                    d.as_secs().max(1)
                ),
                None => "Waiting for user approval on the screen overlay. Continue background work or poll with request_id.".to_string(),
            };
            let entry = RequestEntry {
                request_id: request_id.clone(),
                seed: seed.clone(),
                reason,
                steps,
                created_ms: now_wall,
                deadline_ms,
                deadline_at,
                status: RequestStatus::Pending,
                results: Vec::new(),
                lease_ms: None,
                aborted_at_step: None,
                note,
                journaled: false,
                notify: Arc::new(Notify::new()),
            };
            let snap = entry.snapshot();
            to_publish.push(snap.clone());
            st.pending_by_session
                .insert(seed.session_id, request_id.clone());
            st.order.push(request_id.clone());
            st.requests.insert(request_id, entry);
            st.prune_old();
            self.sync_overlay_prompt(daemon, &st);

            let start_listener = st.approve_abort.is_none();
            let start_watcher = !st.watcher_running;
            if start_watcher {
                st.watcher_running = true;
            }
            (snap, to_publish, start_listener, start_watcher)
        };

        for ev in &events_to_publish {
            daemon.events.publish_screen_event(ev);
        }

        if should_start_listener {
            self.ensure_approve_listener(daemon);
        }
        if should_start_watcher {
            spawn_supervisor(Arc::clone(daemon), Arc::clone(&self.watcher_notify));
        } else {
            self.watcher_notify.notify_one();
        }

        snap
    }

    fn ensure_approve_listener(&self, daemon: &Arc<SharedDaemon>) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let mut st = self.lock();
        if st.approve_abort.is_some() {
            return;
        }
        let d = Arc::clone(daemon);
        let task = handle.spawn(async move {
            if let Err(err) = run_approve_listener(d).await {
                eprintln!("linux-desktop-mcp: approve socket listener stopped: {err:#}");
            }
        });
        st.approve_abort = Some(task.abort_handle());
    }

    /// Cancel a pending request owned by `session_id`.
    pub fn cancel_request(
        &self,
        daemon: &SharedDaemon,
        session_id: u64,
        request_id: &str,
    ) -> Result<ScreenRequestSnapshot> {
        let (snap, to_publish) = {
            let mut st = self.lock();
            let mut to_publish = st.expire_due(tokio::time::Instant::now());
            let (was_pending, snap) = {
                let Some(entry) = st.requests.get_mut(request_id) else {
                    drop(st);
                    for ev in &to_publish {
                        daemon.events.publish_screen_event(ev);
                    }
                    bail!("Unknown screen request: `{request_id}`");
                };
                if entry.seed.session_id != session_id {
                    drop(st);
                    for ev in &to_publish {
                        daemon.events.publish_screen_event(ev);
                    }
                    bail!("Unknown screen request: `{request_id}`");
                }
                let was_pending = entry.status == RequestStatus::Pending;
                if was_pending {
                    entry.status = RequestStatus::Cancelled;
                    entry.note = "Cancelled by session.".to_string();
                    entry.notify.notify_waiters();
                }
                (was_pending, entry.snapshot())
            };
            if was_pending {
                if st.pending_by_session.get(&session_id).map(String::as_str) == Some(request_id) {
                    st.pending_by_session.remove(&session_id);
                }
                to_publish.push(snap.clone());
            }
            self.sync_overlay_prompt(daemon, &st);
            (snap, to_publish)
        };
        for ev in &to_publish {
            daemon.events.publish_screen_event(ev);
        }
        Ok(snap)
    }

    /// Cancel any pending request belonging to a session that just disconnected.
    pub fn cancel_session_pending(&self, daemon: &SharedDaemon, session_id: u64) {
        let mut st = self.lock();
        if let Some(req_id) = st.pending_by_session.remove(&session_id)
            && let Some(entry) = st.requests.get_mut(&req_id)
            && entry.status == RequestStatus::Pending
        {
            entry.status = RequestStatus::Cancelled;
            entry.note = "Cancelled (client disconnected).".to_string();
            entry.notify.notify_waiters();
            self.sync_overlay_prompt(daemon, &st);
        }
    }

    /// Record a user's Allow/Deny decision (from the overlay or notification handler).
    /// Idempotent if the request is no longer pending.
    pub fn decide(
        &self,
        daemon: &Arc<SharedDaemon>,
        request_id: &str,
        allow: bool,
    ) -> Result<RequestStatus> {
        if activity::stop_active(daemon.activity.dir()) {
            self.deny_all_for_stop(daemon);
            let st = self.lock();
            return st
                .requests
                .get(request_id)
                .map(|e| e.status)
                .ok_or_else(|| anyhow!("Unknown screen request: `{request_id}`"));
        }

        let (status, spawn_lease, to_publish) = {
            let mut st = self.lock();
            let mut to_publish = st.expire_due(tokio::time::Instant::now());
            let (sid, status, spawn, decided_snap) = {
                let Some(entry) = st.requests.get_mut(request_id) else {
                    drop(st);
                    for ev in &to_publish {
                        daemon.events.publish_screen_event(ev);
                    }
                    bail!("Unknown screen request: `{request_id}`");
                };
                if entry.status != RequestStatus::Pending {
                    let s = entry.status;
                    drop(st);
                    for ev in &to_publish {
                        daemon.events.publish_screen_event(ev);
                    }
                    return Ok(s);
                }
                let sid = entry.seed.session_id;
                let spawn = if allow {
                    entry.status = RequestStatus::Approved;
                    entry.note = "Approved by user; lease is running.".to_string();
                    entry.notify.notify_waiters();
                    true
                } else {
                    entry.status = RequestStatus::Denied;
                    entry.note = "Denied by user.".to_string();
                    entry.notify.notify_waiters();
                    false
                };
                (sid, entry.status, spawn, entry.snapshot())
            };
            to_publish.push(decided_snap);
            if st.pending_by_session.get(&sid).map(String::as_str) == Some(request_id) {
                st.pending_by_session.remove(&sid);
            }
            self.sync_overlay_prompt(daemon, &st);
            (status, spawn, to_publish)
        };

        for ev in &to_publish {
            daemon.events.publish_screen_event(ev);
        }

        if spawn_lease {
            let d = Arc::clone(daemon);
            let rid = request_id.to_string();
            tokio::spawn(async move {
                run_lease(d, rid).await;
            });
        }
        Ok(status)
    }

    /// Poll a request owned by `session_id`, optionally waiting up to `wait_ms` for it to reach
    /// a terminal state (`denied`, `expired`, `cancelled`, `done`, `aborted`).
    pub async fn poll_or_wait(
        &self,
        daemon: &SharedDaemon,
        session_id: u64,
        request_id: &str,
        wait_ms: u64,
    ) -> Result<ScreenRequestSnapshot> {
        let wait_deadline = (wait_ms > 0)
            .then(|| tokio::time::Instant::now() + Duration::from_millis(wait_ms.min(MAX_WAIT_MS)));

        loop {
            if activity::stop_active(daemon.activity.dir()) {
                self.deny_all_for_stop(daemon);
            }

            let (expired, res) = {
                let mut st = self.lock();
                let expired = st.expire_due(tokio::time::Instant::now());
                if !expired.is_empty() {
                    self.sync_overlay_prompt(daemon, &st);
                }
                let res = match st.requests.get(request_id) {
                    Some(entry) if entry.seed.session_id == session_id => Ok((
                        entry.snapshot(),
                        Arc::clone(&entry.notify),
                        entry.deadline_at,
                    )),
                    _ => Err(anyhow!("Unknown screen request: `{request_id}`")),
                };
                (expired, res)
            };
            for ev in &expired {
                daemon.events.publish_screen_event(ev);
            }
            let (snap, notify, req_deadline) = res?;

            if snap.status.is_terminal() {
                return Ok(snap);
            }
            let Some(until) = wait_deadline else {
                return Ok(snap);
            };
            let now = tokio::time::Instant::now();
            if now >= until {
                return Ok(snap);
            }
            let wake_at = match req_deadline {
                Some(dl) if dl < until => dl,
                _ => until,
            };
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            tokio::select! {
                () = notified => {}
                () = tokio::time::sleep_until(wake_at) => {}
                () = tokio::time::sleep(STOP_POLL_INTERVAL) => {}
            }
        }
    }

    /// Deny every pending request and signal any active lease to abort because panic `STOP` is
    /// engaged.
    pub fn deny_all_for_stop(&self, daemon: &SharedDaemon) {
        let denied = {
            let mut st = self.lock();
            let mut denied = Vec::new();
            for entry in st.requests.values_mut() {
                if entry.status == RequestStatus::Pending {
                    entry.status = RequestStatus::Denied;
                    entry.note = "Denied: panic stop is active.".to_string();
                    entry.notify.notify_waiters();
                    denied.push(entry.snapshot());
                }
            }
            st.pending_by_session.clear();
            if let Some(flag) = &st.lease_cancel {
                flag.store(true, Ordering::Release);
            }
            if !denied.is_empty() {
                self.sync_overlay_prompt(daemon, &st);
            }
            denied
        };
        for ev in &denied {
            daemon.events.publish_screen_event(ev);
        }
    }

    /// Drain newly-finished terminal requests for `session_id` so `desktop_review` lists them.
    pub fn take_unreviewed_terminal(&self, session_id: u64) -> Vec<ScreenRequestSnapshot> {
        let mut st = self.lock();
        let st = &mut *st;
        let mut out = Vec::new();
        for id in &st.order {
            if let Some(entry) = st.requests.get_mut(id)
                && entry.seed.session_id == session_id
                && entry.status.is_terminal()
                && !entry.journaled
            {
                entry.journaled = true;
                out.push(entry.snapshot());
            }
        }
        out
    }

    /// Snapshot of a request by ID (without session filter; used by tests and diagnostics).
    #[cfg(test)]
    pub fn get_snapshot(&self, request_id: &str) -> Option<ScreenRequestSnapshot> {
        let st = self.lock();
        st.requests.get(request_id).map(RequestEntry::snapshot)
    }

    /// Abort the `approve-<pid>.sock` listener and unlink our socket file on daemon shutdown.
    pub fn shutdown(&self, state_dir: &Path) {
        let mut st = self.lock();
        if let Some(abort) = st.approve_abort.take() {
            abort.abort();
        }
        if let Some(flag) = &st.lease_cancel {
            flag.store(true, Ordering::Release);
        }
        for entry in st.requests.values_mut() {
            if entry.status == RequestStatus::Pending {
                entry.status = RequestStatus::Cancelled;
                entry.note = "Cancelled (daemon shutting down).".to_string();
                entry.notify.notify_waiters();
            }
        }
        st.pending_by_session.clear();
        drop(st);
        let sock = activity::approve_socket_path(state_dir, std::process::id());
        if std::fs::symlink_metadata(&sock).is_ok_and(|m| m.file_type().is_socket()) {
            let _ = std::fs::remove_file(&sock);
        }
    }
}

/// Supervisor loop: wakes on deadline expiry or panic `STOP` while any request is pending or a
/// lease is active; exits cleanly (0 Hz) when idle.
fn spawn_supervisor(daemon: Arc<SharedDaemon>, notify: Arc<Notify>) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        loop {
            if activity::stop_active(daemon.activity.dir()) {
                daemon.screen_requests.deny_all_for_stop(&daemon);
            }
            let (expired, next_wake) = {
                let mut st = daemon.screen_requests.lock();
                let expired = st.expire_due(tokio::time::Instant::now());
                if !expired.is_empty() {
                    daemon.screen_requests.sync_overlay_prompt(&daemon, &st);
                }
                let wake = if !st.has_active_work() {
                    st.watcher_running = false;
                    None
                } else {
                    let stop_tick = tokio::time::Instant::now() + STOP_POLL_INTERVAL;
                    Some(match st.next_deadline() {
                        Some(dl) if dl < stop_tick => dl,
                        _ => stop_tick,
                    })
                };
                (expired, wake)
            };
            for ev in &expired {
                daemon.events.publish_screen_event(ev);
            }
            let Some(next_wake) = next_wake else {
                return;
            };
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            tokio::select! {
                () = notified => {}
                () = tokio::time::sleep_until(next_wake) => {}
            }
        }
    });
}

/// Listen on `<state_dir>/approve-<pid>.sock` (`0600`, `SO_PEERCRED` same uid) for Allow/Deny
/// messages from the overlay or notification handler.
async fn run_approve_listener(daemon: Arc<SharedDaemon>) -> Result<()> {
    let dir = daemon.activity.dir().to_path_buf();
    activity::ensure_dir(&dir)?;
    let sock_path = activity::approve_socket_path(&dir, std::process::id());
    remove_stale_socket(&sock_path)?;
    let listener = UnixListener::bind(&sock_path)
        .with_context(|| format!("Failed to bind approve socket {}", sock_path.display()))?;
    std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("Failed to chmod 0600 {}", sock_path.display()))?;
    let expected_uid = activity::current_uid();

    loop {
        let (stream, _) = match listener.accept().await {
            Ok(conn) => conn,
            Err(err) => {
                eprintln!("linux-desktop-mcp: approve socket accept error: {err}");
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            }
        };
        match stream.peer_cred() {
            Ok(cred) if cred.uid() == expected_uid => {}
            Ok(cred) => {
                eprintln!(
                    "linux-desktop-mcp: rejected approve socket connection from uid {} (expected {})",
                    cred.uid(),
                    expected_uid
                );
                continue;
            }
            Err(_) => continue,
        }
        let d = Arc::clone(&daemon);
        tokio::spawn(async move {
            let (rd, mut wr) = stream.into_split();
            let mut reader = BufReader::new(rd);
            let mut buf = Vec::with_capacity(256);
            let reply = match read_bounded_line_with_partial_timeout(
                &mut reader,
                &mut buf,
                MAX_APPROVE_LINE_BYTES,
                Some(Duration::from_secs(2)),
            )
            .await
            {
                Ok(Some(line)) => match serde_json::from_str::<ApprovalDecision>(line.trim()) {
                    Ok(dec) => {
                        let allow = match dec.decision.as_str() {
                            "allow" => Some(true),
                            "deny" => Some(false),
                            _ => None,
                        };
                        match allow {
                            Some(a) => match d.screen_requests.decide(&d, &dec.request_id, a) {
                                Ok(status) => json!({"ok": true, "status": status}),
                                Err(err) => json!({"ok": false, "error": format!("{err:#}")}),
                            },
                            None => json!({"ok": false, "error": "decision must be allow or deny"}),
                        }
                    }
                    Err(err) => json!({"ok": false, "error": format!("invalid JSON: {err}")}),
                },
                Ok(None) => return,
                Err(err) => json!({"ok": false, "error": format!("{err:#}")}),
            };
            let mut payload = serde_json::to_vec(&reply).unwrap_or_default();
            payload.push(b'\n');
            let _ = tokio::time::timeout(Duration::from_secs(1), wr.write_all(&payload)).await;
            let _ = wr.shutdown().await;
        });
    }
}

/// Synchronous client helper used by the overlay (and notification fallback) to send an
/// Allow/Deny decision to the owning daemon over `approve-<daemon_pid>.sock`.
pub fn send_approval(dir: &Path, daemon_pid: u32, request_id: &str, allow: bool) -> Result<()> {
    let sock_path = activity::approve_socket_path(dir, daemon_pid);
    let mut stream = StdUnixStream::connect(&sock_path)
        .with_context(|| format!("Failed to connect to {}", sock_path.display()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let msg = ApprovalDecision {
        request_id: request_id.to_string(),
        decision: if allow { "allow" } else { "deny" }.to_string(),
    };
    let mut payload = serde_json::to_vec(&msg)?;
    payload.push(b'\n');
    stream.write_all(&payload)?;
    stream.flush()?;
    let mut line = String::new();
    let mut reader = StdBufReader::new(stream);
    let _ = reader.read_line(&mut line);
    Ok(())
}

/// RAII guard that restores the user's focused window, pointer position, and visible workspace,
/// and clears the lease overlay state. If dropped before [`RestoreGuard::restore_now`] finishes
/// (e.g. due to a panic, early return, or task cancellation), `Drop` spawns an async restore task.
pub struct RestoreGuard {
    daemon: Arc<SharedDaemon>,
    restore_window_id: Option<String>,
    restore_workspace: Option<String>,
    restore_pointer: Option<(i32, i32)>,
    restored: bool,
}

impl RestoreGuard {
    pub fn new(
        daemon: Arc<SharedDaemon>,
        restore_window_id: Option<String>,
        restore_workspace: Option<String>,
        restore_pointer: Option<(i32, i32)>,
    ) -> Self {
        Self {
            daemon,
            restore_window_id,
            restore_workspace,
            restore_pointer,
            restored: false,
        }
    }

    /// Perform full restoration synchronously in the current async task and disarm `Drop`.
    pub async fn restore_now(&mut self, input: Option<&mut InputState>) -> bool {
        let ok = restore_desktop(
            &self.daemon,
            input,
            self.restore_window_id.as_deref(),
            self.restore_workspace.as_deref(),
            self.restore_pointer,
        )
        .await;
        self.daemon.activity.set_active_lease(None);
        self.restored = true;
        ok
    }
}

impl Drop for RestoreGuard {
    fn drop(&mut self) {
        if self.restored {
            return;
        }
        self.daemon.activity.set_active_lease(None);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let daemon = Arc::clone(&self.daemon);
        let win_id = self.restore_window_id.clone();
        let ws = self.restore_workspace.clone();
        let ptr = self.restore_pointer;
        handle.spawn(async move {
            let _ = restore_desktop(&daemon, None, win_id.as_deref(), ws.as_deref(), ptr).await;
        });
    }
}

/// Restore user focus, pointer position, and confirm the user's visible workspace returned.
async fn restore_desktop(
    daemon: &SharedDaemon,
    input: Option<&mut InputState>,
    restore_window_id: Option<&str>,
    restore_workspace: Option<&str>,
    restore_pointer: Option<(i32, i32)>,
) -> bool {
    let mut ok = true;
    if let Some(win_id) = restore_window_id {
        if daemon.backend.focus_window(win_id).await.is_err() {
            ok = false;
        } else {
            // Give the compositor a brief moment to switch back to the user's workspace.
            for _ in 0..FOCUS_VERIFY_ATTEMPTS {
                let ws_ok = match (
                    restore_workspace,
                    daemon.backend.visible_workspaces().await.ok().flatten(),
                ) {
                    (Some(want), Some(vis)) => vis.iter().any(|v| v == want),
                    _ => true,
                };
                let focus_ok = daemon
                    .backend
                    .list_windows()
                    .await
                    .ok()
                    .is_none_or(|ws| ws.iter().any(|w| w.id == win_id && w.focused));
                if ws_ok && focus_ok {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }

    if let Some((px, py)) = restore_pointer {
        match input {
            Some(inp) => {
                if inp.move_pointer_for_restore(daemon, px, py).await.is_err() {
                    ok = false;
                }
            }
            None => {
                let mut guard = daemon.input_lock.lock().await;
                if guard
                    .move_pointer_for_restore(daemon, px, py)
                    .await
                    .is_err()
                {
                    ok = false;
                }
            }
        }
    }

    if let (Some(want), Ok(Some(vis))) =
        (restore_workspace, daemon.backend.visible_workspaces().await)
        && !vis.iter().any(|v| v == want)
    {
        ok = false;
    }

    ok
}

fn pointer_moved_away(expected: (i32, i32), actual: (i32, i32)) -> bool {
    let (dx, dy) = (
        (actual.0 - expected.0) as i64,
        (actual.1 - expected.1) as i64,
    );
    dx * dx + dy * dy > USER_MOVED_THRESHOLD_PX * USER_MOVED_THRESHOLD_PX
}

fn focus_matches_target(windows: &[WindowInfo], seed: &SessionSeed) -> Option<String> {
    let focused = windows.iter().find(|w| w.focused)?;
    let same_win = focused.id == seed.window_id;
    let same_app_popup = seed.window_pid.is_some()
        && focused.pid == seed.window_pid
        && focused.workspace == seed.window_workspace;
    if same_win || same_app_popup {
        None
    } else {
        Some(focused.class.clone())
    }
}

/// Execute an approved screen lease: snapshot user state, focus agent window, run declared steps
/// with user-activity & cap checks, and always restore via [`RestoreGuard`].
async fn run_lease(daemon: Arc<SharedDaemon>, request_id: String) {
    let (seed, steps) = {
        let st = daemon.screen_requests.lock();
        let Some(entry) = st.requests.get(&request_id) else {
            return;
        };
        if entry.status != RequestStatus::Approved {
            return;
        }
        (entry.seed.clone(), entry.steps.clone())
    };

    let lease_start = tokio::time::Instant::now();
    let lease_cap = daemon.lease_max();
    let cancel_flag = Arc::new(AtomicBool::new(false));

    // Serialize against all other input on the daemon.
    let mut input = daemon.input_lock.lock().await;

    {
        let mut st = daemon.screen_requests.lock();
        st.active_lease_id = Some(request_id.clone());
        st.lease_cancel = Some(Arc::clone(&cancel_flag));
        daemon.screen_requests.sync_overlay_prompt(&daemon, &st);
    }

    let mut results: Vec<StepResult> = Vec::with_capacity(steps.len());
    let mut aborted_at_step: Option<usize> = None;
    let mut abort_reason: Option<String> = None;
    // Windows the app opened during the lease (dialogs, pickers), named in the result note.
    let mut opened_note: Option<String> = None;

    // Pre-flight checks before touching focus or screen.
    if let Err(err) = daemon.require_writable("desktop_request_screen").await {
        abort_reason = Some(format!("{err:#}"));
    }

    let mut restore_guard: Option<RestoreGuard> = None;

    // The user just clicked Allow and their hand is often still on the mouse: start once the
    // pointer has been still for 300 ms (at most 1.5 s), or the first step reads as the user
    // taking the pointer back (three of 13 leases in a YouTube run aborted that way).
    if abort_reason.is_none() {
        let settle_end = tokio::time::Instant::now() + Duration::from_millis(1500);
        let mut last = daemon.backend.cursor_pos().await.ok().flatten();
        let mut still_since = tokio::time::Instant::now();
        while tokio::time::Instant::now() < settle_end {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let now = daemon.backend.cursor_pos().await.ok().flatten();
            if now != last {
                last = now;
                still_since = tokio::time::Instant::now();
            } else if still_since.elapsed() >= Duration::from_millis(300) {
                break;
            }
        }
    }
    // Windows of the target app known by the end of the lease (late dialogs are the others).
    let mut app_pid: Option<i32> = None;
    let mut known_at_end: Vec<String> = Vec::new();

    if abort_reason.is_none() {
        // 1. Record user's focused window, workspace, and pointer position.
        let windows_before = match daemon.backend.list_windows().await {
            Ok(ws) => ws,
            Err(err) => {
                abort_reason = Some(format!("Failed to list windows before lease: {err:#}"));
                Vec::new()
            }
        };

        if abort_reason.is_none() {
            let user_focused = windows_before.iter().find(|w| w.focused).cloned();
            let user_workspace = match user_focused.as_ref().map(|w| w.workspace.clone()) {
                Some(ws) => Some(ws),
                None => daemon
                    .backend
                    .visible_workspaces()
                    .await
                    .ok()
                    .flatten()
                    .and_then(|v| v.into_iter().next()),
            };
            let user_pointer = daemon.backend.cursor_pos().await.ok().flatten();

            // Verify target window still exists and is on an allowed workspace.
            let target_now = windows_before.iter().find(|w| w.id == seed.window_id);
            let allowed = daemon.allowed_workspaces();
            if target_now.is_none() {
                abort_reason = Some(format!(
                    "Requested window `{}` ({}) closed before lease started",
                    seed.window_class, seed.window_id
                ));
            } else if !allowed.is_empty()
                && let Some(w) = target_now
                && !allowed.contains(&w.workspace)
            {
                abort_reason = Some(format!(
                    "Requested window `{}` moved to disallowed workspace {}",
                    w.class, w.workspace
                ));
            } else {
                // Arm restore guard BEFORE changing focus or overlay state.
                restore_guard = Some(RestoreGuard::new(
                    Arc::clone(&daemon),
                    user_focused.map(|w| w.id),
                    user_workspace,
                    user_pointer,
                ));

                // 2. Overlay: solid orange border + countdown badge.
                let ends_at_ms = activity::now_ms().saturating_add(lease_cap.as_millis() as u64);
                daemon.activity.set_active_lease(Some(ActiveLease {
                    request_id: request_id.clone(),
                    window_label: seed.window_class.clone(),
                    ends_at_ms,
                }));

                // 3. Focus the agent's window and verify it took focus.
                if let Err(err) = daemon.backend.focus_window(&seed.window_id).await {
                    abort_reason =
                        Some(format!("Failed to focus `{}`: {err:#}", seed.window_class));
                } else {
                    let mut focused_ok = false;
                    for _ in 0..FOCUS_VERIFY_ATTEMPTS {
                        if cancel_flag.load(Ordering::Acquire)
                            || activity::stop_active(daemon.activity.dir())
                        {
                            abort_reason = Some("panic stop is active".to_string());
                            break;
                        }
                        if lease_start.elapsed() >= lease_cap {
                            abort_reason =
                                Some(format!("lease exceeded {} ms cap", lease_cap.as_millis()));
                            break;
                        }
                        if daemon.backend.list_windows().await.ok().is_some_and(|ws| {
                            ws.iter().any(|w| w.id == seed.window_id && w.focused)
                        }) {
                            focused_ok = true;
                            break;
                        }
                        tokio::time::sleep(FOCUS_VERIFY_DELAY).await;
                    }
                    if abort_reason.is_none() && !focused_ok {
                        abort_reason =
                            Some(format!("Focusing `{}` did not take", seed.window_class));
                    }
                }
            }
        }
    }

    // 4. Run the declared steps in order with user-activity and cap checks.
    if abort_reason.is_none() {
        let mut expected_pointer = daemon.backend.cursor_pos().await.ok().flatten();
        let mut lease_session = ClientSession::for_screen_lease(Arc::clone(&daemon), &seed);
        let windows_at_start = daemon.backend.list_windows().await.unwrap_or_default();
        let target_pid = windows_at_start
            .iter()
            .find(|w| w.id == seed.window_id)
            .and_then(|w| w.pid);

        for (idx, step) in steps.iter().enumerate() {
            let step_num = idx + 1;

            if cancel_flag.load(Ordering::Acquire) || activity::stop_active(daemon.activity.dir()) {
                aborted_at_step = Some(step_num);
                abort_reason = Some("panic stop is active".to_string());
                break;
            }
            if let Err(err) = daemon.lock_guard().check_unlocked().await {
                aborted_at_step = Some(step_num);
                abort_reason = Some(format!("{err:#}"));
                break;
            }
            let elapsed = lease_start.elapsed();
            if elapsed >= lease_cap {
                aborted_at_step = Some(step_num);
                abort_reason = Some(format!("lease exceeded {} ms cap", lease_cap.as_millis()));
                break;
            }
            if let Ok(ws) = daemon.backend.list_windows().await
                && let Some(other) = focus_matches_target(&ws, &seed)
            {
                aborted_at_step = Some(step_num);
                abort_reason = Some(format!("focus changed to `{other}`"));
                break;
            }
            if let (Some(exp), Ok(Some(cur))) =
                (expected_pointer, daemon.backend.cursor_pos().await)
                && pointer_moved_away(exp, cur)
            {
                aborted_at_step = Some(step_num);
                abort_reason = Some("user moved pointer".to_string());
                break;
            }

            // Prepare step args: force real input mode and skip per-step observe snapshots.
            let mut step_args = step.args.clone();
            if let Some(obj) = step_args.as_object_mut() {
                obj.insert("observe".into(), json!("none"));
                if matches!(step.tool.as_str(), "desktop_press" | "desktop_type")
                    && !obj.contains_key("pointer")
                {
                    obj.insert("pointer".into(), json!(true));
                }
            }

            let ptr_before = input.last_pointer_pos();
            let remaining = lease_cap.saturating_sub(lease_start.elapsed());
            let exec = tokio::time::timeout(
                remaining,
                lease_session.exec_tool(&step.tool, &step_args, None, Some(&mut *input), None),
            )
            .await;

            match exec {
                Err(_) => {
                    aborted_at_step = Some(step_num);
                    abort_reason = Some(format!("lease exceeded {} ms cap", lease_cap.as_millis()));
                    break;
                }
                Ok(Ok(content)) => {
                    let output = content
                        .first()
                        .and_then(|c| c.get("text"))
                        .and_then(Value::as_str)
                        .and_then(|t| t.lines().next())
                        .unwrap_or("ok")
                        .to_string();
                    results.push(StepResult {
                        step: step_num,
                        tool: step.tool.clone(),
                        ok: true,
                        output: Some(output),
                        error: None,
                    });
                }
                Ok(Err(err)) => {
                    results.push(StepResult {
                        step: step_num,
                        tool: step.tool.clone(),
                        ok: false,
                        output: None,
                        error: Some(format!("{err:#}")),
                    });
                    // Stop running further steps on error (the user's screen is restored below).
                    break;
                }
            }

            // Update expected pointer and detect user pointer takeover during the step.
            let ptr_after = input.last_pointer_pos();
            if let Ok(Some(cur)) = daemon.backend.cursor_pos().await {
                if ptr_after != ptr_before {
                    if let Some(placed) = ptr_after {
                        if pointer_moved_away(placed, cur) {
                            aborted_at_step = Some(step_num);
                            abort_reason = Some("user moved pointer".to_string());
                            break;
                        }
                        expected_pointer = Some(cur);
                    }
                } else if let Some(exp) = expected_pointer
                    && pointer_moved_away(exp, cur)
                {
                    aborted_at_step = Some(step_num);
                    abort_reason = Some("user moved pointer".to_string());
                    break;
                }
            }

            if idx + 1 < steps.len() {
                let gap = STEP_GAP.min(lease_cap.saturating_sub(lease_start.elapsed()));
                if !gap.is_zero() {
                    tokio::time::sleep(gap).await;
                }
            }
        }

        if abort_reason.is_none() {
            // The app's windows right after the last step; the linger ends when that set changes
            // (a click opened a picker, or Enter closed one), so the app finishes with focus.
            let app_ids = |ws: &[WindowInfo]| -> Vec<String> {
                let mut ids: Vec<String> = ws
                    .iter()
                    .filter(|w| target_pid.is_none() || w.pid == target_pid)
                    .map(|w| w.id.clone())
                    .collect();
                ids.sort();
                ids
            };
            let after_steps = daemon
                .backend
                .list_windows()
                .await
                .map(|ws| app_ids(&ws))
                .unwrap_or_default();
            let linger_end = tokio::time::Instant::now()
                + LEASE_LINGER.min(lease_cap.saturating_sub(lease_start.elapsed()));
            while tokio::time::Instant::now() < linger_end {
                if let Ok(ws) = daemon.backend.list_windows().await
                    && app_ids(&ws) != after_steps
                {
                    // Let a new window map and take focus before the screen goes back.
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    break;
                }
                // The user reaching for the mouse ends the linger (not an abort: steps are done).
                if let (Some(exp), Ok(Some(cur))) =
                    (expected_pointer, daemon.backend.cursor_pos().await)
                    && pointer_moved_away(exp, cur)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            app_pid = target_pid;
            // Windows the app opened during the lease and still has open.
            if let Ok(ws) = daemon.backend.list_windows().await {
                known_at_end = ws.iter().map(|w| w.id.clone()).collect();
                let new: Vec<String> = ws
                    .iter()
                    .filter(|w| {
                        !windows_at_start.iter().any(|b| b.id == w.id)
                            && (target_pid.is_none() || w.pid == target_pid)
                    })
                    .map(|w| format!("`{}` ({}, workspace {})", w.title, w.id, w.workspace))
                    .collect();
                if !new.is_empty() {
                    opened_note = Some(new.join(", "));
                }
            }
        }
    }

    // 5. Always restore user window, pointer, and visible workspace.
    let restored = restore_guard.is_some();
    if let Some(mut guard) = restore_guard {
        guard.restore_now(Some(&mut input)).await;
    } else {
        daemon.activity.set_active_lease(None);
    }
    // A dialog the app opens after the screen went back (a slow file picker) maps on the user's
    // workspace: move it to the agent's workspace and give the user their focus back.
    // Only after a completed lease: `known_at_end` lists every window that existed then, so the
    // app's other windows elsewhere (a browser's windows on other workspaces) are never moved.
    if restored && app_pid.is_some() && !known_at_end.is_empty() {
        let daemon2 = Arc::clone(&daemon);
        let target_ws = seed.window_workspace.clone();
        let known = known_at_end.clone();
        tokio::spawn(async move {
            let user_focus = daemon2
                .backend
                .list_windows()
                .await
                .ok()
                .and_then(|ws| ws.into_iter().find(|w| w.focused).map(|w| w.id));
            let end = tokio::time::Instant::now() + Duration::from_secs(4);
            let mut moved: Vec<String> = Vec::new();
            while tokio::time::Instant::now() < end {
                tokio::time::sleep(Duration::from_millis(150)).await;
                let Ok(ws) = daemon2.backend.list_windows().await else {
                    continue;
                };
                let late: Vec<String> = ws
                    .iter()
                    .filter(|w| {
                        w.pid == app_pid
                            && w.workspace != target_ws
                            && !known.contains(&w.id)
                            && !moved.contains(&w.id)
                    })
                    .map(|w| w.id.clone())
                    .collect();
                for id in late {
                    if matches!(
                        daemon2
                            .backend
                            .move_window_to_workspace(&id, &target_ws)
                            .await,
                        Ok(true)
                    ) {
                        moved.push(id.clone());
                        if let Some(ref f) = user_focus
                            && *f != id
                        {
                            let _ = daemon2.backend.focus_window(f).await;
                        }
                    }
                }
            }
        });
    }

    let lease_ms = lease_start.elapsed().as_millis() as u64;
    drop(input);

    // 6. Publish terminal result and refresh overlay prompt if another request is waiting.
    let terminal_snap = {
        let mut st = daemon.screen_requests.lock();
        st.active_lease_id = None;
        st.lease_cancel = None;
        let mut terminal_snap = None;
        if let Some(entry) = st.requests.get_mut(&request_id) {
            entry.results = results;
            entry.lease_ms = Some(lease_ms);
            entry.aborted_at_step = aborted_at_step;
            if let Some(why) = abort_reason {
                entry.status = RequestStatus::Aborted;
                entry.note = match aborted_at_step {
                    Some(s) => format!("Aborted at step {s}: {why}; screen restored."),
                    None => format!("Aborted: {why}; screen restored."),
                };
            } else {
                entry.status = RequestStatus::Done;
                let failed = entry.results.iter().filter(|r| !r.ok).count();
                entry.note = if failed == 0 {
                    "Lease completed and screen restored.".to_string()
                } else {
                    format!("Lease finished with {failed} failed step(s) and screen restored.")
                };
                if let Some(ref opened) = opened_note {
                    entry.note.push_str(&format!(
                        " The app opened {opened}: it stays where it opened; snapshot it to work in it \
                         (dialogs such as file pickers accept background input)."
                    ));
                }
            }
            entry.notify.notify_waiters();
            terminal_snap = Some(entry.snapshot());
        }
        daemon.screen_requests.sync_overlay_prompt(&daemon, &st);
        daemon.screen_requests.watcher_notify.notify_one();
        terminal_snap
    };
    if let Some(snap) = &terminal_snap {
        daemon.events.publish_screen_event(snap);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a11y::element_map::UiElement;
    use crate::backends::CompositorBackend;
    use crate::mcp::{FakeAtspi, FakeAtspiNode, FakeUinput};
    use crate::types::Rect;
    use async_trait::async_trait;
    use image::RgbImage;

    struct LeaseMockState {
        windows: Vec<WindowInfo>,
        visible_workspaces: Vec<String>,
        cursor: Arc<Mutex<(i32, i32)>>,
        focus_log: Vec<String>,
    }

    struct LeaseMockBackend {
        state: Arc<Mutex<LeaseMockState>>,
    }

    impl LeaseMockBackend {
        fn new() -> (Self, Arc<Mutex<LeaseMockState>>) {
            let state = Arc::new(Mutex::new(LeaseMockState {
                windows: vec![
                    WindowInfo {
                        id: "0xuser".into(),
                        class: "kitty".into(),
                        title: "zsh".into(),
                        workspace: "1".into(),
                        rect: Rect::new(0, 0, 1200, 900),
                        focused: true,
                        pid: Some(100),
                    },
                    WindowInfo {
                        id: "0xagent".into(),
                        class: "gtk4_app".into(),
                        title: "Account signup".into(),
                        workspace: "9".into(),
                        rect: Rect::new(0, 0, 800, 600),
                        focused: false,
                        pid: Some(200),
                    },
                ],
                visible_workspaces: vec!["1".into()],
                cursor: Arc::new(Mutex::new((900, 500))),
                focus_log: Vec::new(),
            }));
            (
                Self {
                    state: Arc::clone(&state),
                },
                state,
            )
        }
    }

    #[async_trait]
    impl CompositorBackend for LeaseMockBackend {
        fn name(&self) -> &'static str {
            "lease-mock"
        }

        async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
            Ok(self.state.lock().unwrap().windows.clone())
        }

        async fn focus_window(&self, window_id: &str) -> Result<()> {
            let mut st = self.state.lock().unwrap();
            st.focus_log.push(window_id.to_string());
            let mut target_ws = None;
            for w in &mut st.windows {
                w.focused = w.id == window_id;
                if w.focused {
                    target_ws = Some(w.workspace.clone());
                }
            }
            if let Some(ws) = target_ws {
                st.visible_workspaces = vec![ws];
            }
            Ok(())
        }

        async fn capture_screen(&self, _region: Option<Rect>) -> Result<RgbImage> {
            Ok(RgbImage::new(16, 16))
        }

        async fn desktop_bounds(&self) -> Result<Rect> {
            Ok(Rect::new(0, 0, 1920, 1080))
        }

        async fn visible_workspaces(&self) -> Result<Option<Vec<String>>> {
            Ok(Some(self.state.lock().unwrap().visible_workspaces.clone()))
        }

        async fn cursor_pos(&self) -> Result<Option<(i32, i32)>> {
            Ok(Some(*self.state.lock().unwrap().cursor.lock().unwrap()))
        }
    }

    fn tmp_state_dir(tag: &str) -> std::path::PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("ldm-sr-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    async fn call_tool(session: &mut ClientSession, name: &str, args: Value) -> Value {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        });
        session.handle_request(req).await.unwrap()["result"].clone()
    }

    fn result_json(res: &Value) -> Value {
        assert_ne!(
            res.get("isError").and_then(Value::as_bool),
            Some(true),
            "{res}"
        );
        let txt = res["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(txt).unwrap()
    }

    fn result_text(res: &Value) -> &str {
        res["content"][0]["text"].as_str().unwrap()
    }

    #[tokio::test]
    async fn state_machine_pending_deny_cancel_replace_and_visible_refusal() {
        let dir = tmp_state_dir("sm");
        let (backend, _mock) = LeaseMockBackend::new();
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");

        // Requesting a window on a visible workspace is refused.
        let vis_res = call_tool(
            &mut s1,
            "desktop_request_screen",
            json!({
                "window_id": "0xuser",
                "reason": "test",
                "steps": [{"tool": "desktop_hotkey", "args": {"keys": ["Return"]}}]
            }),
        )
        .await;
        assert_eq!(vis_res["isError"], true);
        assert!(result_text(&vis_res).contains("visible workspace"));

        // Request on hidden workspace returns pending immediately and publishes Asking prompt.
        let r1 = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "window_id": "0xagent",
                    "reason": "tick I agree",
                    "steps": [{"tool": "desktop_press", "args": {"x": 120, "y": 80}}]
                }),
            )
            .await,
        );
        assert_eq!(r1["status"], "pending");
        let id1 = r1["request_id"].as_str().unwrap().to_string();
        let agg = activity::aggregate(&dir);
        assert_eq!(agg.state, activity::State::Asking);
        assert_eq!(
            agg.pending_prompt.as_ref().map(|p| p.request_id.as_str()),
            Some(id1.as_str())
        );

        // Second request from same session cancels the first.
        let r2 = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "window_id": "0xagent",
                    "reason": "second try",
                    "steps": [{"tool": "desktop_press", "args": {"x": 120, "y": 80}}]
                }),
            )
            .await,
        );
        assert_eq!(r2["status"], "pending");
        let id2 = r2["request_id"].as_str().unwrap().to_string();
        assert_ne!(id1, id2);
        let r1_after = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": id1}),
            )
            .await,
        );
        assert_eq!(r1_after["status"], "cancelled");

        // Deny transitions r2 to denied and clears the pending prompt from activity state.
        assert_eq!(
            daemon.screen_requests.decide(&daemon, &id2, false).unwrap(),
            RequestStatus::Denied
        );
        let r2_after = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": id2}),
            )
            .await,
        );
        assert_eq!(r2_after["status"], "denied");
        let agg = activity::aggregate(&dir);
        assert!(agg.pending_prompt.is_none());
        assert_ne!(agg.state, activity::State::Asking);

        // Explicit cancel on a third request.
        let r3 = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "window_id": "0xagent",
                    "reason": "will cancel",
                    "steps": [{"tool": "desktop_hotkey", "args": {"keys": ["Return"]}}]
                }),
            )
            .await,
        );
        let id3 = r3["request_id"].as_str().unwrap().to_string();
        let cancelled = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": id3, "cancel": true}),
            )
            .await,
        );
        assert_eq!(cancelled["status"], "cancelled");

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn approved_lease_via_approve_socket_runs_steps_restores_and_journals() {
        let dir = tmp_state_dir("approve-sock");
        let (backend, mock) = LeaseMockBackend::new();
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(cursor_arc),
        });
        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");

        let created = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "window_id": "0xagent",
                    "reason": "tick GTK4 check box and submit",
                    "steps": [
                        {"tool": "desktop_press", "args": {"x": 200, "y": 150}},
                        {"tool": "desktop_hotkey", "args": {"keys": ["Return"]}}
                    ]
                }),
            )
            .await,
        );
        let req_id = created["request_id"].as_str().unwrap().to_string();
        assert_eq!(created["status"], "pending");

        // Wait briefly for approve-<pid>.sock to bind, then send Allow over the real Unix socket.
        let sock = activity::approve_socket_path(&dir, std::process::id());
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(sock.exists(), "approve socket should be bound");

        let dir_c = dir.clone();
        let rid_c = req_id.clone();
        tokio::task::spawn_blocking(move || {
            send_approval(&dir_c, std::process::id(), &rid_c, true).unwrap();
        })
        .await
        .unwrap();

        let done = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": req_id, "wait_ms": 5000}),
            )
            .await,
        );
        assert_eq!(done["status"], "done", "{done}");
        assert!(done["lease_ms"].as_u64().is_some());
        let results = done["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["ok"], true);
        assert_eq!(results[1]["ok"], true);

        // Verify user's window, visible workspace, and pointer were restored.
        {
            let st = mock.lock().unwrap();
            assert_eq!(st.focus_log, vec!["0xagent", "0xuser"]);
            assert_eq!(st.visible_workspaces, vec!["1"]);
            assert!(st.windows.iter().any(|w| w.id == "0xuser" && w.focused));
            assert_eq!(*st.cursor.lock().unwrap(), (900, 500));
        }
        let ulog = daemon.fake_uinput_log();
        assert!(ulog.iter().any(|e| e == "press:Left:200,150"), "{ulog:?}");
        assert!(ulog.iter().any(|e| e == "hotkey:Return"), "{ulog:?}");
        assert_eq!(
            ulog.last().map(String::as_str),
            Some("restore_pointer:900,500")
        );

        // Verify desktop_review lists the screen request with reason, outcome, lease length, and steps.
        let rev = call_tool(&mut s1, "desktop_review", json!({})).await;
        let rev_text = result_text(&rev);
        assert!(rev_text.contains("screen request"), "{rev_text}");
        assert!(rev_text.contains("tick GTK4 check box"), "{rev_text}");
        assert!(rev_text.contains("ms lease"), "{rev_text}");
        assert!(rev_text.contains("step 1 (desktop_press)"), "{rev_text}");
        assert!(rev_text.contains("step 2 (desktop_hotkey)"), "{rev_text}");

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mouse_move_during_lease_aborts_with_step_index_and_restores() {
        let dir = tmp_state_dir("mouse-abort");
        let (backend, mock) = LeaseMockBackend::new();
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let cursor_hook = Arc::clone(&cursor_arc);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: Some(Box::new(move |entry| {
                // Simulate the user grabbing the mouse right after step 1 clicks.
                if entry.starts_with("press:") {
                    *cursor_hook.lock().unwrap() = (400, 400);
                }
            })),
            cursor: Some(cursor_arc),
        });
        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");

        let created = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "window_id": "0xagent",
                    "reason": "two clicks",
                    "steps": [
                        {"tool": "desktop_press", "args": {"x": 100, "y": 100}},
                        {"tool": "desktop_hotkey", "args": {"keys": ["Return"]}}
                    ]
                }),
            )
            .await,
        );
        let req_id = created["request_id"].as_str().unwrap().to_string();
        daemon
            .screen_requests
            .decide(&daemon, &req_id, true)
            .unwrap();

        let aborted = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": req_id, "wait_ms": 5000}),
            )
            .await,
        );
        assert_eq!(aborted["status"], "aborted", "{aborted}");
        assert_eq!(aborted["aborted_at_step"], 1);
        assert!(
            aborted["note"]
                .as_str()
                .unwrap()
                .contains("user moved pointer"),
            "{aborted}"
        );
        // Step 2 must NOT have run.
        let ulog = daemon.fake_uinput_log();
        assert!(!ulog.iter().any(|e| e.starts_with("hotkey:")), "{ulog:?}");
        // Focus and original user pointer (900, 500) must be restored.
        assert_eq!(*mock.lock().unwrap().cursor.lock().unwrap(), (900, 500));
        assert!(
            mock.lock()
                .unwrap()
                .windows
                .iter()
                .any(|w| w.id == "0xuser" && w.focused)
        );

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn focus_change_during_lease_aborts_before_next_step_and_restores() {
        let dir = tmp_state_dir("focus-abort");
        let (backend, mock) = LeaseMockBackend::new();
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let mock_hook = Arc::clone(&mock);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: Some(Box::new(move |entry| {
                // Simulate user Alt-Tabbing back to kitty right after step 1.
                if entry.starts_with("press:") {
                    let mut st = mock_hook.lock().unwrap();
                    for w in &mut st.windows {
                        w.focused = w.id == "0xuser";
                    }
                    st.visible_workspaces = vec!["1".into()];
                }
            })),
            cursor: Some(cursor_arc),
        });
        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");

        let created = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "window_id": "0xagent",
                    "reason": "two steps",
                    "steps": [
                        {"tool": "desktop_press", "args": {"x": 100, "y": 100}},
                        {"tool": "desktop_hotkey", "args": {"keys": ["Return"]}}
                    ]
                }),
            )
            .await,
        );
        let req_id = created["request_id"].as_str().unwrap().to_string();
        daemon
            .screen_requests
            .decide(&daemon, &req_id, true)
            .unwrap();

        let aborted = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": req_id, "wait_ms": 5000}),
            )
            .await,
        );
        assert_eq!(aborted["status"], "aborted", "{aborted}");
        assert_eq!(aborted["aborted_at_step"], 2);
        assert!(
            aborted["note"].as_str().unwrap().contains("focus changed"),
            "{aborted}"
        );
        assert!(
            !daemon
                .fake_uinput_log()
                .iter()
                .any(|e| e.starts_with("hotkey:"))
        );

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_expires_after_deadline_s() {
        let dir = tmp_state_dir("deadline");
        let (backend, _mock) = LeaseMockBackend::new();
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");

        let created = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "window_id": "0xagent",
                    "reason": "claim queue slot",
                    "steps": [{"tool": "desktop_press", "args": {"x": 50, "y": 50}}],
                    "deadline_s": 5
                }),
            )
            .await,
        );
        let req_id = created["request_id"].as_str().unwrap().to_string();
        assert_eq!(created["status"], "pending");

        tokio::time::advance(Duration::from_secs(4)).await;
        let mid = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": req_id}),
            )
            .await,
        );
        assert_eq!(mid["status"], "pending");

        tokio::time::advance(Duration::from_secs(2)).await;
        let exp = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": req_id}),
            )
            .await,
        );
        assert_eq!(exp["status"], "expired");
        assert_eq!(exp["note"], "not approved in time");

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pending_request_blocks_real_input_across_sessions_but_allows_background() {
        let dir = tmp_state_dir("block-real");
        let (backend, mock) = LeaseMockBackend::new();
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(cursor_arc),
        });
        let mut fake = FakeAtspi::default();
        fake.nodes.insert(
            "/btn/ok".into(),
            FakeAtspiNode {
                actions: vec!["click".into()],
                action_succeeds: true,
                ..Default::default()
            },
        );
        daemon.set_fake_atspi(fake);

        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent-1");
        let mut s2 = ClientSession::new(Arc::clone(&daemon), "agent-2");
        // Seed s2 with an AT-SPI element on 0xagent.
        s2.window_key = Some("0xagent".into());
        s2.elements = ElementMap::from_elements(vec![UiElement {
            id: "e1".into(),
            bus: ":1.9".into(),
            path: "/btn/ok".into(),
            role: "push button".into(),
            name: "OK".into(),
            rect: Rect::new(10, 10, 40, 20),
            depth: 1,
            focused: false,
            enabled: true,
            checked: false,
            expanded: None,
            value: None,
            parent: None,
            modal: None,
            offscreen: false,
            full_name: None,
        }]);
        s2.shown_ids.insert("e1".into());

        // Session 1 opens a pending screen request.
        let r = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "window_id": "0xagent",
                    "reason": "need click",
                    "steps": [{"tool": "desktop_press", "args": {"x": 20, "y": 20}}]
                }),
            )
            .await,
        );
        let req_id = r["request_id"].as_str().unwrap().to_string();

        // Session 2's real input calls are refused.
        let hk = call_tool(&mut s2, "desktop_hotkey", json!({"keys": ["a"]})).await;
        assert_eq!(hk["isError"], true);
        assert!(
            result_text(&hk).contains("screen request is waiting for the user"),
            "{hk}"
        );
        let click = call_tool(&mut s2, "desktop_press", json!({"x": 10, "y": 10})).await;
        assert_eq!(click["isError"], true);
        assert!(
            result_text(&click).contains("screen request is waiting for the user"),
            "{click}"
        );
        assert!(daemon.fake_uinput_log().is_empty());

        // Session 2's background AT-SPI press STILL works!
        let bg = call_tool(
            &mut s2,
            "desktop_press",
            json!({"element_id": "e1", "pointer": false, "action_settle_ms": 0, "observe": "none"}),
        )
        .await;
        assert_ne!(
            bg.get("isError").and_then(Value::as_bool),
            Some(true),
            "{bg}"
        );

        // Once cancelled, real input is allowed again.
        let _ = call_tool(
            &mut s1,
            "desktop_request_screen",
            json!({"request_id": req_id, "cancel": true}),
        )
        .await;
        let hk_ok = call_tool(
            &mut s2,
            "desktop_hotkey",
            json!({"keys": ["a"], "observe": "none"}),
        )
        .await;
        assert_ne!(
            hk_ok.get("isError").and_then(Value::as_bool),
            Some(true),
            "{hk_ok}"
        );

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn steps_aimed_at_another_window_or_disallowed_tool_are_refused() {
        let dir = tmp_state_dir("validate");
        let (backend, _mock) = LeaseMockBackend::new();
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");

        // Step targeting another window via target.window -> refused.
        let bad_win = call_tool(
            &mut s1,
            "desktop_request_screen",
            json!({
                "window_id": "0xagent",
                "reason": "sneaky",
                "steps": [{"tool": "desktop_press", "args": {"target": {"name": "Run", "window": "kitty"}}}]
            }),
        )
        .await;
        assert_eq!(bad_win["isError"], true);
        assert!(
            result_text(&bad_win).contains("not the requested window"),
            "{bad_win}"
        );

        // Raw coordinates outside the requested window (0,0 800x600) -> refused, press and drag.
        for steps in [
            json!([{"tool": "desktop_press", "args": {"x": 900, "y": 50}}]),
            json!([{"tool": "desktop_drag", "args": {"x1": 10, "y1": 10, "x2": 10, "y2": 700}}]),
            json!([{"tool": "desktop_scroll", "args": {"x": -5, "y": 10, "dy": 3}}]),
        ] {
            let outside = call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"window_id": "0xagent", "reason": "stray click", "steps": steps}),
            )
            .await;
            assert_eq!(outside["isError"], true, "{steps}");
            assert!(
                result_text(&outside).contains("outside the requested window"),
                "{outside}"
            );
        }
        // Inside the window: accepted (pending), also with the short tool name `drag`.
        let inside = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "window_id": "0xagent",
                    "reason": "inside",
                    "steps": [{"tool": "drag", "args": {"x1": 10, "y1": 10, "x2": 700, "y2": 500}}]
                }),
            )
            .await,
        );
        assert_eq!(inside["status"], "pending", "{inside}");
        let id = inside["request_id"].as_str().unwrap().to_string();
        call_tool(
            &mut s1,
            "desktop_request_screen",
            json!({"request_id": id, "cancel": true}),
        )
        .await;

        // Step with disallowed tool (desktop_focus) -> refused.
        let bad_tool = call_tool(
            &mut s1,
            "desktop_request_screen",
            json!({
                "window_id": "0xagent",
                "reason": "wrong tool",
                "steps": [{"tool": "desktop_focus", "args": {"window_id": "0xuser"}}]
            }),
        )
        .await;
        assert_eq!(bad_tool["isError"], true);
        assert!(result_text(&bad_tool).contains("not allowed"), "{bad_tool}");

        // Element ID from a snapshot of another window -> refused.
        s1.window_key = Some("0xuser".into());
        s1.elements = ElementMap::from_elements(vec![UiElement {
            id: "e5".into(),
            bus: String::new(),
            path: String::new(),
            role: "push button".into(),
            name: "Close".into(),
            rect: Rect::new(10, 10, 40, 20),
            depth: 1,
            focused: false,
            enabled: true,
            checked: false,
            expanded: None,
            value: None,
            parent: None,
            modal: None,
            offscreen: false,
            full_name: None,
        }]);
        s1.shown_ids.insert("e5".into());
        let bad_el = call_tool(
            &mut s1,
            "desktop_request_screen",
            json!({
                "window_id": "0xagent",
                "reason": "cross-window element",
                "steps": [{"tool": "desktop_press", "args": {"element_id": "e5"}}]
            }),
        )
        .await;
        assert_eq!(bad_el["isError"], true);
        assert!(
            result_text(&bad_el).contains("belongs to a different window"),
            "{bad_el}"
        );

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn restore_guard_restores_on_drop_and_panic() {
        let dir = tmp_state_dir("restore-drop");
        let (backend, mock) = LeaseMockBackend::new();
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(cursor_arc),
        });

        // Switch focus & pointer to agent window, publish ActiveLease, then panic with guard alive.
        daemon.backend.focus_window("0xagent").await.unwrap();
        *mock.lock().unwrap().cursor.lock().unwrap() = (111, 222);
        daemon.activity.set_active_lease(Some(ActiveLease {
            request_id: "r9".into(),
            window_label: "gtk4_app".into(),
            ends_at_ms: activity::now_ms() + 10_000,
        }));

        let d = Arc::clone(&daemon);
        let panicked = tokio::spawn(async move {
            let _guard =
                RestoreGuard::new(d, Some("0xuser".into()), Some("1".into()), Some((777, 333)));
            panic!("simulated lease panic");
        })
        .await;
        assert!(panicked.is_err());

        // Give the spawned Drop restore task a moment to run.
        for _ in 0..50 {
            if *mock.lock().unwrap().cursor.lock().unwrap() == (777, 333) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(*mock.lock().unwrap().cursor.lock().unwrap(), (777, 333));
        assert!(
            mock.lock()
                .unwrap()
                .windows
                .iter()
                .any(|w| w.id == "0xuser" && w.focused)
        );
        assert!(activity::aggregate(&dir).active_lease.is_none());

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn panic_stop_denies_pending_and_aborts_lease() {
        let dir = tmp_state_dir("stop");
        let (backend, mock) = LeaseMockBackend::new();
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        let dir_hook = dir.clone();
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: Some(Box::new(move |entry| {
                if entry.starts_with("press:") {
                    let _ = activity::engage_stop(&dir_hook);
                }
            })),
            cursor: Some(cursor_arc),
        });
        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");

        // 1. STOP engaged while pending -> request becomes denied.
        let r1 = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "window_id": "0xagent",
                    "reason": "pending during stop",
                    "steps": [{"tool": "desktop_hotkey", "args": {"keys": ["Return"]}}]
                }),
            )
            .await,
        );
        let id1 = r1["request_id"].as_str().unwrap().to_string();
        activity::engage_stop(&dir).unwrap();
        let r1_after = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": id1}),
            )
            .await,
        );
        assert_eq!(r1_after["status"], "denied");
        assert!(r1_after["note"].as_str().unwrap().contains("panic stop"));
        assert!(activity::aggregate(&dir).pending_prompt.is_none());

        // 2. Lift STOP, start lease, engage STOP during step 1 -> aborts and restores.
        activity::release_stop(&dir).unwrap();
        let r2 = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "window_id": "0xagent",
                    "reason": "stop mid-lease",
                    "steps": [
                        {"tool": "desktop_press", "args": {"x": 100, "y": 100}},
                        {"tool": "desktop_hotkey", "args": {"keys": ["Return"]}}
                    ]
                }),
            )
            .await,
        );
        let id2 = r2["request_id"].as_str().unwrap().to_string();
        daemon.screen_requests.decide(&daemon, &id2, true).unwrap();
        let r2_after = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": id2, "wait_ms": 5000}),
            )
            .await,
        );
        assert_eq!(r2_after["status"], "aborted", "{r2_after}");
        assert!(r2_after["note"].as_str().unwrap().contains("panic stop"));
        assert!(
            mock.lock()
                .unwrap()
                .windows
                .iter()
                .any(|w| w.id == "0xuser" && w.focused)
        );
        assert_eq!(*mock.lock().unwrap().cursor.lock().unwrap(), (900, 500));

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
