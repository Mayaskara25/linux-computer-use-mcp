//! Screen-access requests and short server-driven leases (`desktop_request_screen`).
//!
//! When an agent works on a hidden workspace and hits a step that requires real input
//! (GTK4 check buttons, Qt5 combo boxes, apps without an accessibility tree), it asks
//! the user up front for the specific steps to run. While any request is pending, the
//! daemon refuses all real (`/dev/uinput`) input from every session so no agent can click
//! the Allow button itself. On user approval, the server runs the declared steps in a
//! bounded lease and always restores focus, pointer position, and visible workspace.

use std::collections::{HashMap, HashSet, VecDeque};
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

use super::events::{HandoverEvent, HandoverEventState};
use super::{
    ClientSession, InputAccess, InputState, SharedDaemon, ShotTransform, USER_MOVED_THRESHOLD_PX,
    read_bounded_line_with_partial_timeout, remove_stale_socket, windows_matching,
};
use crate::a11y::element_map::ElementMap;
use crate::activity::{
    self, ActiveLease, HandoverCandidate, PendingPrompt, PickerOffer, PromptKind,
};
use crate::input::uinput::HandoverBindings;
use crate::types::WindowInfo;

pub const DEFAULT_LEASE_MAX_MS: u64 = 10_000;
pub const HARD_LEASE_MAX_MS: u64 = 30_000;
pub const MAX_SCREEN_REQUEST_STEPS: usize = 10;
pub const MAX_WAIT_MS: u64 = 30_000;
/// Grace period after a handover's stated estimate passes without an update before ending it.
pub const HANDOVER_GRACE: Duration = Duration::from_secs(15);
/// Maximum seconds allowed in a single handover estimate update (sanity bound, not a total cap).
pub const MAX_HANDOVER_ESTIMATE_S: u64 = 1800;
/// Time a user-offered handover waits for the agent's initial `estimate_s` before ending.
pub const USER_OFFERED_ESTIMATE_TIMEOUT: Duration = Duration::from_secs(20);
/// Window in which 2 approved step requests for the same window trigger the handover repetition nudge.
pub const REPETITION_WINDOW: Duration = Duration::from_secs(5 * 60);
pub const REPETITION_THRESHOLD: usize = 2;
/// Minimum time a newly opened picker must remain visible on screen before `offer_handover`
/// is accepted (prevents a same-UID script from issuing `open_picker` and `offer_handover` in
/// <1 ms before the overlay renders a single frame).
pub const MIN_PICKER_DISPLAY: Duration = Duration::from_millis(200);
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
pub const HANDOVER_OTHER_SESSION_BLOCK: &str = "Input blocked: another session has an active screen handover (background AT-SPI calls stay allowed)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequestStatus {
    Pending,
    Approved,
    Active,
    Denied,
    Expired,
    Cancelled,
    Done,
    Aborted,
    Ended,
}

impl RequestStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Active => "active",
            Self::Denied => "denied",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
            Self::Done => "done",
            Self::Aborted => "aborted",
            Self::Ended => "ended",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Denied
                | Self::Expired
                | Self::Cancelled
                | Self::Done
                | Self::Aborted
                | Self::Ended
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
    #[serde(default)]
    pub mode: PromptKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimate_s: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<String>,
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
        if self.mode == PromptKind::Handover {
            obj.insert("mode".into(), json!("handover"));
        }
        obj.insert("status".into(), json!(self.status));
        if let Some(est) = self.estimate_s {
            obj.insert("estimate_s".into(), json!(est));
        }
        if let Some(ref why) = self.end_reason {
            obj.insert("reason".into(), json!(why));
        }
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

/// Wire payload written by the overlay, notification handler, or `takeback` CLI to
/// `approve-<pid>.sock`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalDecision {
    #[serde(default)]
    pub request_id: String,
    /// `"allow"` | `"deny"` | `"handover"` | `"offer_handover"` | `"open_picker"` |
    /// `"close_picker"` | `"takeback"`.
    pub decision: String,
    /// Target session ID for `"offer_handover"` (clicked on the overlay's session picker card).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<u64>,
    /// Target window ID for `"offer_handover"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
    /// Single-use token from `HANDOVER_PICKER` for `"offer_handover"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picker_token: Option<String>,
}

/// Lightweight snapshot of the currently active handover, used by `ClientSession` to confine
/// real input to the handover window without holding `ScreenRequestManager`'s mutex.
#[derive(Debug, Clone)]
pub struct HandoverInfo {
    pub request_id: String,
    pub session_id: u64,
    pub window_id: String,
    pub window_class: String,
    pub window_workspace: String,
    pub window_pid: Option<i32>,
    /// Window IDs (other than `window_id`) that already existed before the handover started.
    /// Pre-existing sibling windows of the same multi-window app (e.g. another Firefox window)
    /// are NOT reachable; only newly-opened dialogs/popups of `window_pid` on `window_workspace`
    /// are allowed during the handover.
    pub preexisting_other_windows: HashSet<String>,
    /// Live compositor key bindings snapshotted when the handover started (or `StaticOnly` /
    /// `LoadFailed` if the backend cannot list bindings or failed to read them).
    pub bindings: HandoverBindings,
}

impl HandoverInfo {
    /// True if `w` is the handover window itself or a newly-opened dialog/popup of the same app
    /// on the handover workspace.
    pub fn matches_window(&self, w: &WindowInfo) -> bool {
        w.id == self.window_id
            || (self.window_pid.is_some()
                && w.pid == self.window_pid
                && w.workspace == self.window_workspace
                && !self.preexisting_other_windows.contains(&w.id))
    }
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
    kind: PromptKind,
    estimate_s: Option<u64>,
    /// True when this step request was created for a `--confirm-before` gated click (never offers
    /// "Let it finish" or counts toward the handover repetition nudge).
    confirm_gated: bool,
    offer_handover: bool,
    /// Set on the 2nd+ approved step request for the same window within 5 minutes so the
    /// completed lease's result carries the repetition handover hint.
    handover_nudge: bool,
    steps: Vec<StepSpec>,
    created_ms: u64,
    deadline_ms: Option<u64>,
    deadline_at: Option<tokio::time::Instant>,
    status: RequestStatus,
    results: Vec<StepResult>,
    lease_ms: Option<u64>,
    aborted_at_step: Option<usize>,
    end_reason: Option<String>,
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
            mode: self.kind,
            estimate_s: self.estimate_s,
            end_reason: self.end_reason.clone(),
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
            kind: self.kind,
            estimate_s: self.estimate_s,
            offer_handover: self.offer_handover,
        }
    }
}

struct ActiveHandover {
    request_id: String,
    session_id: u64,
    window_id: String,
    window_class: String,
    window_label: String,
    window_workspace: String,
    window_pid: Option<i32>,
    preexisting_other_windows: HashSet<String>,
    bindings: HandoverBindings,
    started_at: tokio::time::Instant,
    estimate_s: Option<u64>,
    estimate_expires_at: tokio::time::Instant,
    hard_ends_at: tokio::time::Instant,
    estimate_expires_wall_ms: u64,
    estimate_updated_wall_ms: Option<u64>,
    hard_ends_wall_ms: u64,
    awaiting_estimate: bool,
    restore_guard: Option<RestoreGuard>,
}

impl ActiveHandover {
    fn info(&self) -> HandoverInfo {
        HandoverInfo {
            request_id: self.request_id.clone(),
            session_id: self.session_id,
            window_id: self.window_id.clone(),
            window_class: self.window_class.clone(),
            window_workspace: self.window_workspace.clone(),
            window_pid: self.window_pid,
            preexisting_other_windows: self.preexisting_other_windows.clone(),
            bindings: self.bindings.clone(),
        }
    }

    fn to_active_lease(&self) -> ActiveLease {
        ActiveLease {
            request_id: self.request_id.clone(),
            window_label: self.window_label.clone(),
            ends_at_ms: self.estimate_expires_wall_ms,
            handover: true,
            daemon_pid: std::process::id(),
            estimate_updated_ms: self.estimate_updated_wall_ms,
            hard_ends_at_ms: Some(self.hard_ends_wall_ms),
            awaiting_estimate: self.awaiting_estimate,
        }
    }
}

/// In-memory session-picker offer issued by this daemon on `"open_picker"`.
/// This daemon is the sole source of truth for its own picker tokens: forged files on disk
/// (`HANDOVER_PICKER` or tampered `state-<pid>.json`) can never satisfy `offer_handover`.
struct IssuedPicker {
    token: String,
    issued_at: tokio::time::Instant,
    expires_at: tokio::time::Instant,
    candidates: Vec<HandoverCandidate>,
}

#[derive(Default)]
struct ManagerState {
    next_id: u64,
    requests: HashMap<String, RequestEntry>,
    order: Vec<String>,
    pending_by_session: HashMap<u64, String>,
    active_lease_id: Option<String>,
    lease_cancel: Option<Arc<AtomicBool>>,
    active_handover: Option<ActiveHandover>,
    /// True while `start_handover` is focusing the window, preventing double-starts.
    handover_starting: bool,
    /// Owning session of the handover currently in `start_handover`, if any.
    handover_starting_session: Option<u64>,
    /// Set by `takeback`, `STOP`, or owning-session disconnect while `start_handover` is in flight.
    handover_start_cancel: bool,
    /// Sessions that have disconnected (guards `start_handover` against activating a handover for
    /// a session that disconnected mid-startup).
    disconnected_sessions: HashSet<u64>,
    /// Recently consumed single-use picker tokens (bounded, defeats replay).
    used_picker_tokens: VecDeque<String>,
    /// Currently open picker offer issued by this daemon in memory (cleared on use, cancel,
    /// expiry, handover start, or STOP).
    issued_picker: Option<IssuedPicker>,
    /// Reason the last handover ended per session (reported once on the session's next real-input
    /// attempt as `Input blocked: handover ended (<reason>)`).
    last_ended_handover: HashMap<u64, String>,
    /// One-time note appended to the owning session's next tool result after a user-offered
    /// handover (asks for `estimate_s` within 20 s).
    pending_handover_note: HashMap<u64, String>,
    /// Connected sessions that have a session window (published for `linux-desktop-mcp handover`).
    session_candidates: HashMap<u64, HandoverCandidate>,
    /// Timestamps of approved step requests per `(session_id, window_id)` for the 5-minute
    /// repetition nudge.
    approved_step_history: HashMap<(u64, String), Vec<tokio::time::Instant>>,
    approve_abort: Option<tokio::task::AbortHandle>,
    watcher_running: bool,
}

impl ManagerState {
    fn oldest_pending_prompt(&self, daemon_pid: u32) -> Option<PendingPrompt> {
        if self.active_lease_id.is_some() {
            // Never present a clickable Allow/Deny prompt while a step lease is driving the pointer.
            return None;
        }
        self.order
            .iter()
            .filter_map(|id| self.requests.get(id))
            .find(|e| e.status == RequestStatus::Pending)
            .map(|e| e.pending_prompt(daemon_pid))
    }

    fn next_deadline(&self) -> Option<tokio::time::Instant> {
        let prompt_dl = self
            .requests
            .values()
            .filter(|e| e.status == RequestStatus::Pending)
            .filter_map(|e| e.deadline_at)
            .min();
        let handover_dl = self.active_handover.as_ref().map(|h| h.hard_ends_at);
        let picker_dl = self.issued_picker.as_ref().map(|p| p.expires_at);
        [prompt_dl, handover_dl, picker_dl]
            .into_iter()
            .flatten()
            .min()
    }

    fn has_active_work(&self) -> bool {
        self.active_lease_id.is_some()
            || self.active_handover.is_some()
            || self.handover_starting
            || self.issued_picker.is_some()
            || self
                .requests
                .values()
                .any(|e| e.status == RequestStatus::Pending)
    }

    fn recent_approved_steps(
        &mut self,
        session_id: u64,
        window_id: &str,
        now: tokio::time::Instant,
    ) -> usize {
        let key = (session_id, window_id.to_string());
        if let Some(times) = self.approved_step_history.get_mut(&key) {
            times.retain(|t| now.saturating_duration_since(*t) <= REPETITION_WINDOW);
            times.len()
        } else {
            0
        }
    }

    fn record_approved_step(
        &mut self,
        session_id: u64,
        window_id: &str,
        now: tokio::time::Instant,
    ) -> usize {
        let key = (session_id, window_id.to_string());
        let times = self.approved_step_history.entry(key).or_default();
        times.retain(|t| now.saturating_duration_since(*t) <= REPETITION_WINDOW);
        times.push(now);
        times.len()
    }

    fn sorted_candidates(&self) -> Vec<HandoverCandidate> {
        let mut out: Vec<HandoverCandidate> = self.session_candidates.values().cloned().collect();
        out.sort_by_key(|c| (c.daemon_pid, c.session_id));
        out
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

    fn sync_active_lease(&self, daemon: &SharedDaemon) {
        let lease = {
            let st = self.lock();
            st.active_handover
                .as_ref()
                .map(ActiveHandover::to_active_lease)
        };
        daemon.activity.set_active_lease(lease);
    }

    /// Snapshot of the currently active handover, if any.
    pub fn active_handover(&self) -> Option<HandoverInfo> {
        let st = self.lock();
        st.active_handover.as_ref().map(ActiveHandover::info)
    }

    /// True if `session_id` currently owns an active handover.
    pub fn is_handover_owner(&self, session_id: u64) -> bool {
        let st = self.lock();
        st.active_handover
            .as_ref()
            .is_some_and(|h| h.session_id == session_id)
    }

    /// Check if `session_id`'s handover just ended and consume the reason once for reporting
    /// `Input blocked: handover ended (<reason>)` on its next real-input attempt.
    pub fn take_ended_handover_reason(&self, session_id: u64) -> Option<String> {
        let mut st = self.lock();
        st.last_ended_handover.remove(&session_id)
    }

    /// Check if a user-offered handover queued a one-time note for `session_id`'s next tool result.
    pub fn take_pending_handover_note(&self, session_id: u64) -> Option<String> {
        let mut st = self.lock();
        st.pending_handover_note.remove(&session_id)
    }

    /// Mark `session_id` as live (clears any stale disconnected marker).
    pub fn register_session(&self, session_id: u64) {
        let mut st = self.lock();
        st.disconnected_sessions.remove(&session_id);
    }

    /// Register or update a connected session that has a session window (for the `handover`
    /// picker card). Starts `approve-<pid>.sock` if activity publishing is enabled.
    pub fn update_session_candidate(&self, daemon: &Arc<SharedDaemon>, cand: HandoverCandidate) {
        let (candidates, need_listener) = {
            let mut st = self.lock();
            st.session_candidates.insert(cand.session_id, cand);
            let need = daemon.activity.publishing() && st.approve_abort.is_none();
            (st.sorted_candidates(), need)
        };
        daemon.activity.set_handover_candidates(candidates);
        if need_listener {
            self.ensure_approve_listener(daemon);
        }
    }

    /// Remove `session_id` from the handover picker candidate list (e.g. when its window closes,
    /// moves to a disallowed workspace, or the session switches away to `"all"`).
    pub fn remove_session_candidate(&self, daemon: &SharedDaemon, session_id: u64) {
        let (candidates, clear_picker) = {
            let mut st = self.lock();
            let cands = st
                .session_candidates
                .remove(&session_id)
                .map(|_| st.sorted_candidates());
            let mut clear_pk = false;
            if let Some(pk) = st.issued_picker.as_mut() {
                pk.candidates.retain(|c| c.session_id != session_id);
                if pk.candidates.is_empty() {
                    st.issued_picker = None;
                    clear_pk = true;
                }
            }
            (cands, clear_pk)
        };
        if let Some(cands) = candidates {
            daemon.activity.set_handover_candidates(cands);
        }
        if clear_picker {
            daemon.activity.set_pending_picker(None);
        }
    }

    /// Issue a fresh in-memory handover picker token for this daemon's current candidate sessions
    /// and publish it in `state-<pid>.json` so the overlay displays the session picker card.
    /// Never grants a handover and never returns the token over `approve-<pid>.sock`.
    pub fn open_handover_picker(&self, daemon: &Arc<SharedDaemon>) -> Result<usize> {
        if activity::stop_active(daemon.activity.dir()) {
            bail!("{}", activity::STOP_MESSAGE);
        }
        if daemon.read_only {
            bail!("Input blocked: server is running in --read-only mode");
        }
        let now_inst = tokio::time::Instant::now();
        let now_wall = activity::now_ms();
        let ttl = Duration::from_millis(activity::PICKER_OFFER_TTL_MS);

        let (count, offer, start_watcher) = {
            let mut st = self.lock();
            if st.active_handover.is_some() || st.handover_starting {
                bail!("A handover is already active");
            }
            let candidates = st.sorted_candidates();
            if candidates.is_empty() {
                return Ok(0);
            }
            let token = activity::generate_picker_token();
            let offer = PickerOffer {
                token: token.clone(),
                created_ms: now_wall,
                candidates: candidates.clone(),
            };
            let count = candidates.len();
            st.issued_picker = Some(IssuedPicker {
                token,
                issued_at: now_inst,
                expires_at: now_inst + ttl,
                candidates,
            });
            let start_w = !st.watcher_running;
            if start_w {
                st.watcher_running = true;
            }
            (count, offer, start_w)
        };

        daemon.activity.set_pending_picker(Some(offer));
        if start_watcher {
            spawn_supervisor(Arc::clone(daemon), Arc::clone(&self.watcher_notify));
        } else {
            self.watcher_notify.notify_one();
        }
        Ok(count)
    }

    /// Close any open picker offer issued by this daemon (on Cancel, expiry, or another daemon's
    /// picker row being selected).
    pub fn close_handover_picker(&self, daemon: &SharedDaemon) {
        let had = {
            let mut st = self.lock();
            st.issued_picker.take().is_some()
        };
        if had {
            daemon.activity.set_pending_picker(None);
            self.watcher_notify.notify_one();
        }
    }

    /// Expire an open `issued_picker` whose 30 s TTL has elapsed.
    fn expire_picker_if_due(&self, daemon: &SharedDaemon) {
        let expired = {
            let mut st = self.lock();
            if st
                .issued_picker
                .as_ref()
                .is_some_and(|p| tokio::time::Instant::now() >= p.expires_at)
            {
                st.issued_picker = None;
                true
            } else {
                false
            }
        };
        if expired {
            daemon.activity.set_pending_picker(None);
        }
    }

    #[cfg(test)]
    pub fn issued_picker_token(&self) -> Option<String> {
        self.lock().issued_picker.as_ref().map(|p| p.token.clone())
    }

    /// Current sorted list of connected handover candidates.
    pub fn current_candidates(&self) -> Vec<HandoverCandidate> {
        self.lock().sorted_candidates()
    }

    /// Start the `approve-<pid>.sock` listener if not already running (safe to call repeatedly).
    pub fn start_approve_listener(&self, daemon: &Arc<SharedDaemon>) {
        self.ensure_approve_listener(daemon);
    }

    /// Check whether an active handover has passed its hard end time (`estimate + HANDOVER_GRACE`,
    /// or 20 s for an unacknowledged user-offered handover) and end it.
    pub async fn expire_handover_if_due(&self, daemon: &Arc<SharedDaemon>) {
        self.expire_handover_if_due_with_input(daemon, None).await;
    }

    /// Same as [`expire_handover_if_due`], reusing an already-held [`InputState`] lock so callers
    /// running under `daemon.input_lock` never deadlock when restoring the pointer.
    pub async fn expire_handover_if_due_with_input(
        &self,
        daemon: &Arc<SharedDaemon>,
        input: Option<&mut InputState>,
    ) {
        let reason = {
            let st = self.lock();
            st.active_handover.as_ref().and_then(|h| {
                if tokio::time::Instant::now() >= h.hard_ends_at {
                    Some(if h.awaiting_estimate {
                        "no estimate received"
                    } else {
                        "estimate passed"
                    })
                } else {
                    None
                }
            })
        };
        if let Some(why) = reason {
            let _ = self
                .end_handover_with_input(daemon, why, None, false, input)
                .await;
        }
    }

    /// Whether the user gave the screen away since `before` had focus, so `now` having it is wanted.
    pub(super) fn handover_took_focus(&self, now: &WindowInfo, before: &WindowInfo) -> bool {
        let st = self.lock();
        st.handover_starting
            || st
                .active_handover
                .as_ref()
                .map(ActiveHandover::info)
                .is_some_and(|h| h.matches_window(now) && !h.matches_window(before))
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
    #[allow(clippy::too_many_arguments)]
    pub fn create_request(
        &self,
        daemon: &Arc<SharedDaemon>,
        seed: SessionSeed,
        reason: String,
        kind: PromptKind,
        estimate_s: Option<u64>,
        steps: Vec<StepSpec>,
        deadline: Option<Duration>,
        confirm_gated: bool,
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

            // Repetition nudge: after 2 approved step requests for one window within 5 minutes,
            // the next step request's card also shows "Let it finish" even without estimate_s.
            // Never offer "Let it finish" on `--confirm-before` gated requests or while a handover
            // is already active/starting.
            let offer_handover = match kind {
                PromptKind::Handover => false,
                PromptKind::Steps => {
                    !confirm_gated
                        && st.active_handover.is_none()
                        && !st.handover_starting
                        && (estimate_s.is_some()
                            || st.recent_approved_steps(seed.session_id, &seed.window_id, now_inst)
                                >= REPETITION_THRESHOLD)
                }
            };

            let note = match (kind, deadline) {
                (PromptKind::Handover, Some(d)) => format!(
                    "Waiting for user handover approval (auto-expires in {} s). Continue background work or poll with request_id.",
                    d.as_secs().max(1)
                ),
                (PromptKind::Handover, None) => "Waiting for user handover approval on the screen overlay. Continue background work or poll with request_id.".to_string(),
                (PromptKind::Steps, Some(d)) => format!(
                    "Waiting for user approval (auto-expires in {} s). Continue background work or poll with request_id.",
                    d.as_secs().max(1)
                ),
                (PromptKind::Steps, None) => "Waiting for user approval on the screen overlay. Continue background work or poll with request_id.".to_string(),
            };
            let entry = RequestEntry {
                request_id: request_id.clone(),
                seed: seed.clone(),
                reason,
                kind,
                estimate_s,
                confirm_gated,
                offer_handover,
                handover_nudge: false,
                steps,
                created_ms: now_wall,
                deadline_ms,
                deadline_at,
                status: RequestStatus::Pending,
                results: Vec::new(),
                lease_ms: None,
                aborted_at_step: None,
                end_reason: None,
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

    /// Clean up a disconnecting session: remove it from handover candidates, cancel any pending
    /// request, and end any active handover it owns (restoring the user's screen).
    pub fn cancel_session_pending(&self, daemon: &SharedDaemon, session_id: u64) {
        let (candidates, clear_picker, ended_event, dropped_guard) = {
            let mut st = self.lock();
            st.disconnected_sessions.insert(session_id);
            if st.handover_starting && st.handover_starting_session == Some(session_id) {
                st.handover_start_cancel = true;
            }
            let cand_removed = st.session_candidates.remove(&session_id).is_some();
            let mut clear_pk = false;
            if let Some(pk) = st.issued_picker.as_mut() {
                pk.candidates.retain(|c| c.session_id != session_id);
                if pk.candidates.is_empty() {
                    st.issued_picker = None;
                    clear_pk = true;
                }
            }
            st.pending_handover_note.remove(&session_id);
            st.last_ended_handover.remove(&session_id);
            if let Some(req_id) = st.pending_by_session.remove(&session_id)
                && let Some(entry) = st.requests.get_mut(&req_id)
                && entry.status == RequestStatus::Pending
            {
                entry.status = RequestStatus::Cancelled;
                entry.note = "Cancelled (client disconnected).".to_string();
                entry.notify.notify_waiters();
                self.sync_overlay_prompt(daemon, &st);
            }
            let mut ended_ev = None;
            let mut guard = None;
            if st
                .active_handover
                .as_ref()
                .is_some_and(|h| h.session_id == session_id)
                && let Some(mut h) = st.active_handover.take()
            {
                guard = h.restore_guard.take();
                let elapsed_ms = h.started_at.elapsed().as_millis() as u64;
                let reason = "session disconnected".to_string();
                let note = format!("Handover ended ({reason}); screen restored.");
                if let Some(entry) = st.requests.get_mut(&h.request_id) {
                    entry.status = RequestStatus::Ended;
                    entry.lease_ms = Some(elapsed_ms);
                    entry.end_reason = Some(reason.clone());
                    entry.note = note.clone();
                    entry.notify.notify_waiters();
                }
                ended_ev = Some(HandoverEvent {
                    session_id: h.session_id,
                    request_id: h.request_id,
                    window_id: h.window_id,
                    state: HandoverEventState::Ended,
                    estimate_s: h.estimate_s,
                    reason: Some(reason),
                    note,
                });
                self.sync_overlay_prompt(daemon, &st);
            }
            let cands = cand_removed.then(|| st.sorted_candidates());
            (cands, clear_pk, ended_ev, guard)
        };
        if let Some(cands) = candidates {
            daemon.activity.set_handover_candidates(cands);
        }
        if clear_picker {
            daemon.activity.set_pending_picker(None);
        }
        if let Some(ev) = ended_event {
            daemon.activity.set_active_lease(None);
            daemon.events.publish_handover_event(&ev);
            self.watcher_notify.notify_one();
        }
        // Dropping `dropped_guard` spawns `restore_desktop` on the current tokio runtime.
        drop(dropped_guard);
    }

    /// Record a user's Allow/Deny decision (backwards-compatible wrapper around `decide_action`).
    pub fn decide(
        &self,
        daemon: &Arc<SharedDaemon>,
        request_id: &str,
        allow: bool,
    ) -> Result<RequestStatus> {
        self.decide_action(daemon, request_id, if allow { "allow" } else { "deny" })
    }

    /// Record a user's decision from the overlay or notification handler:
    /// `"allow"` (step lease), `"handover"` (Hand over / Let it finish), or `"deny"`.
    /// Idempotent if the request is no longer pending.
    pub fn decide_action(
        &self,
        daemon: &Arc<SharedDaemon>,
        request_id: &str,
        decision: &str,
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

        enum SpawnKind {
            None,
            StepLease,
            Handover { needs_estimate: bool },
        }

        let now_inst = tokio::time::Instant::now();
        let (status, spawn_kind, clear_picker, to_publish) = {
            let mut st = self.lock();
            let mut to_publish = st.expire_due(now_inst);
            if decision == "handover" && (st.active_handover.is_some() || st.handover_starting) {
                drop(st);
                for ev in &to_publish {
                    daemon.events.publish_screen_event(ev);
                }
                bail!("A handover is already active");
            }
            let Some(entry) = st.requests.get(request_id) else {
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
            if decision == "allow" && entry.kind == PromptKind::Handover {
                drop(st);
                for ev in &to_publish {
                    daemon.events.publish_screen_event(ev);
                }
                bail!("Handover request `{request_id}` must be answered with `handover` or `deny`");
            }
            let sid = entry.seed.session_id;
            let wid = entry.seed.window_id.clone();
            let needs_est = entry.estimate_s.is_none();
            let is_confirm_gated = entry.confirm_gated;

            let record_nudge = if decision == "allow"
                && !is_confirm_gated
                && st.active_handover.is_none()
                && !st.handover_starting
            {
                st.record_approved_step(sid, &wid, now_inst) >= REPETITION_THRESHOLD
            } else {
                false
            };

            let (status, spawn, decided_snap) = {
                let entry = st.requests.get_mut(request_id).expect("checked above");
                let spawn = match decision {
                    "allow" => {
                        entry.status = RequestStatus::Approved;
                        entry.handover_nudge = record_nudge;
                        entry.note = "Approved by user; lease is running.".to_string();
                        entry.notify.notify_waiters();
                        SpawnKind::StepLease
                    }
                    "handover" => {
                        entry.kind = PromptKind::Handover;
                        entry.status = RequestStatus::Approved;
                        entry.note = "Handover approved by user; switching to window.".to_string();
                        entry.notify.notify_waiters();
                        SpawnKind::Handover {
                            needs_estimate: needs_est,
                        }
                    }
                    "deny" => {
                        entry.status = RequestStatus::Denied;
                        entry.note = "Denied by user.".to_string();
                        entry.notify.notify_waiters();
                        SpawnKind::None
                    }
                    _ => {
                        drop(st);
                        for ev in &to_publish {
                            daemon.events.publish_screen_event(ev);
                        }
                        bail!("decision must be allow, handover, or deny");
                    }
                };
                (entry.status, spawn, entry.snapshot())
            };
            let mut clear_pk = false;
            if matches!(spawn, SpawnKind::Handover { .. }) {
                st.handover_starting = true;
                st.handover_starting_session = Some(sid);
                st.handover_start_cancel = false;
                if st.issued_picker.take().is_some() {
                    clear_pk = true;
                }
            }
            to_publish.push(decided_snap);
            if st.pending_by_session.get(&sid).map(String::as_str) == Some(request_id) {
                st.pending_by_session.remove(&sid);
            }
            self.sync_overlay_prompt(daemon, &st);
            (status, spawn, clear_pk, to_publish)
        };

        if clear_picker {
            daemon.activity.set_pending_picker(None);
        }

        for ev in &to_publish {
            daemon.events.publish_screen_event(ev);
        }

        match spawn_kind {
            SpawnKind::StepLease => {
                let d = Arc::clone(daemon);
                let rid = request_id.to_string();
                tokio::spawn(async move {
                    run_lease(d, rid).await;
                });
            }
            SpawnKind::Handover { needs_estimate } => {
                let d = Arc::clone(daemon);
                let rid = request_id.to_string();
                tokio::spawn(async move {
                    start_handover(d, rid, needs_estimate).await;
                });
            }
            SpawnKind::None => {}
        }
        Ok(status)
    }

    /// Start a user-offered handover triggered by clicking a session on the overlay's session
    /// picker card (`approve-<pid>.sock` decision `"offer_handover"`).
    ///
    /// Validates solely against this daemon's in-memory `issued_picker` (created when
    /// `"open_picker"` opened the visible overlay picker card): forged files on disk
    /// (`HANDOVER_PICKER` or tampered `state-<pid>.json`) are never consulted and cannot grant
    /// a handover.
    pub async fn offer_handover(
        &self,
        daemon: &Arc<SharedDaemon>,
        session_id: u64,
        window_id: &str,
        picker_token: Option<&str>,
    ) -> Result<ScreenRequestSnapshot> {
        let tok = picker_token.filter(|t| !t.is_empty()).ok_or_else(|| {
            anyhow!("offer_handover requires a picker_token from an active handover picker")
        })?;

        let my_pid = std::process::id();
        let now_inst = tokio::time::Instant::now();
        let mut expired_to_clear = false;
        let precheck: Result<()> = {
            let mut st = self.lock();
            if st.used_picker_tokens.iter().any(|u| u == tok) {
                Err(anyhow!("Handover picker token was already used"))
            } else if let Some(issued) = st.issued_picker.as_ref() {
                if now_inst >= issued.expires_at {
                    st.issued_picker = None;
                    expired_to_clear = true;
                    Err(anyhow!(
                        "Handover picker expired; run `linux-desktop-mcp handover` again"
                    ))
                } else {
                    let tokens_match = tok.len() == issued.token.len()
                        && tok
                            .as_bytes()
                            .iter()
                            .zip(issued.token.as_bytes())
                            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                            == 0;
                    if !tokens_match {
                        Err(anyhow!("Invalid handover picker token"))
                    } else if daemon.activity.publishing()
                        && now_inst.saturating_duration_since(issued.issued_at) < MIN_PICKER_DISPLAY
                    {
                        Err(anyhow!(
                            "Handover picker just opened; wait a moment and click on the overlay card"
                        ))
                    } else if !issued.candidates.iter().any(|c| {
                        c.daemon_pid == my_pid
                            && c.session_id == session_id
                            && c.window_id == window_id
                    }) {
                        Err(anyhow!(
                            "Session {session_id} / window `{window_id}` was not listed on the active handover picker"
                        ))
                    } else {
                        Ok(())
                    }
                }
            } else {
                Err(anyhow!(
                    "No active handover picker issued by this daemon (run `linux-desktop-mcp handover` and click the overlay card)"
                ))
            }
        };
        if expired_to_clear {
            daemon.activity.set_pending_picker(None);
        }
        precheck?;

        daemon.require_writable("handover").await?;

        let windows = daemon.backend.list_windows().await?;
        let win = windows
            .iter()
            .find(|w| w.id == window_id)
            .cloned()
            .ok_or_else(|| anyhow!("Window `{window_id}` is no longer open"))?;
        let allowed = daemon.allowed_workspaces();
        if !allowed.is_empty() && !allowed.contains(&win.workspace) {
            bail!(
                "Window `{}` is on workspace {} (allowed: {})",
                win.class,
                win.workspace,
                allowed.join(", ")
            );
        }

        let (request_id, start_watcher) = {
            let mut st = self.lock();
            if st.used_picker_tokens.iter().any(|u| u == tok) {
                bail!("Handover picker token was already used");
            }
            let Some(issued) = st.issued_picker.as_ref() else {
                bail!(
                    "No active handover picker issued by this daemon (run `linux-desktop-mcp handover` and click the overlay card)"
                );
            };
            if tokio::time::Instant::now() >= issued.expires_at {
                st.issued_picker = None;
                drop(st);
                daemon.activity.set_pending_picker(None);
                bail!("Handover picker expired; run `linux-desktop-mcp handover` again");
            }
            if issued.token != tok {
                bail!("Invalid handover picker token");
            }
            if st.active_handover.is_some() || st.handover_starting {
                bail!("A handover is already active");
            }
            let cand = st
                .session_candidates
                .get(&session_id)
                .cloned()
                .ok_or_else(|| anyhow!("Session {session_id} is no longer connected"))?;
            if cand.window_id != window_id {
                bail!(
                    "Window `{window_id}` is not session {session_id}'s current window (`{}`)",
                    cand.window_id
                );
            }
            // Consume the single-use daemon-issued picker offer atomically under the manager lock.
            st.issued_picker = None;
            if st.used_picker_tokens.len() >= 64 {
                st.used_picker_tokens.pop_front();
            }
            st.used_picker_tokens.push_back(tok.to_string());

            st.next_id += 1;
            let request_id = format!("r{}", st.next_id);
            let now_wall = activity::now_ms();
            let seed = SessionSeed {
                session_id,
                client_name: cand.client,
                elements: ElementMap::default(),
                shown_ids: HashSet::new(),
                last_shot: None,
                window_id: win.id.clone(),
                window_class: win.class.clone(),
                window_title: win.title.clone(),
                window_workspace: win.workspace.clone(),
                window_pid: win.pid,
            };
            let entry = RequestEntry {
                request_id: request_id.clone(),
                seed,
                reason: "User offered handover".to_string(),
                kind: PromptKind::Handover,
                estimate_s: None,
                confirm_gated: false,
                offer_handover: false,
                handover_nudge: false,
                steps: Vec::new(),
                created_ms: now_wall,
                deadline_ms: None,
                deadline_at: None,
                status: RequestStatus::Approved,
                results: Vec::new(),
                lease_ms: None,
                aborted_at_step: None,
                end_reason: None,
                note: "User offered handover; switching to window.".to_string(),
                journaled: false,
                notify: Arc::new(Notify::new()),
            };
            st.order.push(request_id.clone());
            st.requests.insert(request_id.clone(), entry);
            st.prune_old();
            st.handover_starting = true;
            st.handover_starting_session = Some(session_id);
            st.handover_start_cancel = false;
            let start_w = !st.watcher_running;
            if start_w {
                st.watcher_running = true;
            }
            (request_id, start_w)
        };

        daemon.activity.set_pending_picker(None);
        if start_watcher {
            spawn_supervisor(Arc::clone(daemon), Arc::clone(&self.watcher_notify));
        }

        start_handover(Arc::clone(daemon), request_id.clone(), true).await;

        let st = self.lock();
        st.requests
            .get(&request_id)
            .map(RequestEntry::snapshot)
            .ok_or_else(|| anyhow!("Handover `{request_id}` vanished"))
    }

    /// Replace the remaining estimate on an active handover owned by `session_id`.
    /// Works even during the 15 s grace period; keeps the handover alive.
    pub async fn update_handover_estimate(
        &self,
        daemon: &Arc<SharedDaemon>,
        session_id: u64,
        request_id: &str,
        estimate_secs: f64,
    ) -> Result<ScreenRequestSnapshot> {
        if !estimate_secs.is_finite()
            || estimate_secs <= 0.0
            || estimate_secs > MAX_HANDOVER_ESTIMATE_S as f64
        {
            bail!("`estimate_s` must be between 1 and {MAX_HANDOVER_ESTIMATE_S} seconds");
        }
        // If grace already elapsed before this call arrived, end it cleanly rather than reviving.
        self.expire_handover_if_due(daemon).await;

        let est_dur = Duration::from_secs_f64(estimate_secs);
        let est_u64 = estimate_secs.ceil().max(1.0) as u64;
        let now_inst = tokio::time::Instant::now();
        let now_wall = activity::now_ms();

        let (snap, active_lease, event) = {
            let mut st = self.lock();
            let Some(h) = st.active_handover.as_mut() else {
                bail!("Handover `{request_id}` is not active");
            };
            if h.request_id != request_id || h.session_id != session_id {
                bail!("Unknown or inactive handover `{request_id}`");
            }
            h.estimate_s = Some(est_u64);
            h.awaiting_estimate = false;
            h.estimate_expires_at = now_inst + est_dur;
            h.hard_ends_at = h.estimate_expires_at + HANDOVER_GRACE;
            h.estimate_expires_wall_ms = now_wall.saturating_add(est_dur.as_millis() as u64);
            h.estimate_updated_wall_ms = Some(now_wall);
            h.hard_ends_wall_ms = h
                .estimate_expires_wall_ms
                .saturating_add(HANDOVER_GRACE.as_millis() as u64);
            let lease = h.to_active_lease();
            let wid = h.window_id.clone();

            st.pending_handover_note.remove(&session_id);
            let note = format!("Handover estimate updated to {est_u64} s.");
            let snap = if let Some(entry) = st.requests.get_mut(request_id) {
                entry.estimate_s = Some(est_u64);
                entry.note = note.clone();
                entry.snapshot()
            } else {
                bail!("Unknown screen request: `{request_id}`");
            };
            let ev = HandoverEvent {
                session_id,
                request_id: request_id.to_string(),
                window_id: wid,
                state: HandoverEventState::Estimate,
                estimate_s: Some(est_u64),
                reason: None,
                note,
            };
            (snap, lease, ev)
        };

        daemon.activity.set_active_lease(Some(active_lease));
        daemon.events.publish_handover_event(&event);
        self.watcher_notify.notify_one();
        Ok(snap)
    }

    /// End the active handover (if any), restore the user's focused window, workspace, and
    /// pointer via [`RestoreGuard`], and emit `screen.handover` `ended`.
    /// When `expected_owner` is `Some((session_id, request_id))`, verifies ownership (used by
    /// `done: true`; idempotently returns the existing snapshot if already ended).
    pub async fn end_handover(
        &self,
        daemon: &Arc<SharedDaemon>,
        reason: &str,
        expected_owner: Option<(u64, &str)>,
        notify_finished: bool,
    ) -> Result<Option<ScreenRequestSnapshot>> {
        self.end_handover_with_input(daemon, reason, expected_owner, notify_finished, None)
            .await
    }

    /// Same as [`end_handover`], accepting an already-held [`InputState`] lock when called from a
    /// mutating tool path (avoiding deadlock when restoring the pointer), or acquiring
    /// `daemon.input_lock` otherwise so any in-flight nested gated step lease finishes before the
    /// user's screen is restored.
    pub async fn end_handover_with_input(
        &self,
        daemon: &Arc<SharedDaemon>,
        reason: &str,
        expected_owner: Option<(u64, &str)>,
        notify_finished: bool,
        input: Option<&mut InputState>,
    ) -> Result<Option<ScreenRequestSnapshot>> {
        let taken = {
            let mut st = self.lock();
            if let Some((sid, rid)) = expected_owner {
                let matches_active = st
                    .active_handover
                    .as_ref()
                    .is_some_and(|h| h.session_id == sid && h.request_id == rid);
                if !matches_active {
                    let Some(entry) = st.requests.get(rid) else {
                        bail!("Unknown screen request: `{rid}`");
                    };
                    if entry.seed.session_id != sid {
                        bail!("Unknown screen request: `{rid}`");
                    }
                    if entry.status.is_terminal() {
                        return Ok(Some(entry.snapshot()));
                    }
                    bail!(
                        "Request `{rid}` is not an active handover (status: {})",
                        entry.status.as_str()
                    );
                }
            } else if st.handover_starting {
                // Cancel an in-flight `start_handover` (e.g. takeback/STOP pressed mid-focus).
                st.handover_start_cancel = true;
            }
            let Some(h) = st.active_handover.take() else {
                return Ok(None);
            };
            // Abort any nested `--confirm-before` step lease running inside this handover so it
            // stops promptly and does not restore focus back to the agent window afterwards.
            if let Some(flag) = &st.lease_cancel {
                flag.store(true, Ordering::Release);
            }
            st.pending_handover_note.remove(&h.session_id);
            st.last_ended_handover
                .insert(h.session_id, reason.to_string());
            h
        };

        let mut taken = taken;
        let elapsed_ms = taken.started_at.elapsed().as_millis() as u64;
        if let Some(mut guard) = taken.restore_guard.take() {
            match input {
                Some(inp) => {
                    guard.restore_now(Some(inp)).await;
                }
                None => {
                    // Wait for any in-flight real input or nested step lease to release
                    // `input_lock` before restoring the user's window, workspace, and pointer.
                    let mut locked = daemon.input_lock.write().await;
                    guard.restore_now(Some(&mut locked)).await;
                }
            }
        } else {
            self.sync_active_lease(daemon);
        }

        let note = format!("Handover ended ({reason}); screen restored.");
        let (snap, event) = {
            let mut st = self.lock();
            let snap = if let Some(entry) = st.requests.get_mut(&taken.request_id) {
                entry.status = RequestStatus::Ended;
                entry.lease_ms = Some(elapsed_ms);
                entry.end_reason = Some(reason.to_string());
                entry.note = note.clone();
                entry.notify.notify_waiters();
                Some(entry.snapshot())
            } else {
                None
            };
            self.sync_overlay_prompt(daemon, &st);
            let ev = HandoverEvent {
                session_id: taken.session_id,
                request_id: taken.request_id.clone(),
                window_id: taken.window_id.clone(),
                state: HandoverEventState::Ended,
                estimate_s: taken.estimate_s,
                reason: Some(reason.to_string()),
                note,
            };
            (snap, ev)
        };

        daemon.events.publish_handover_event(&event);
        self.watcher_notify.notify_one();
        notify_handover_ended(daemon, reason, notify_finished);
        Ok(snap)
    }

    /// Poll a request owned by `session_id`, optionally waiting up to `wait_ms` for it to reach
    /// a terminal state (`denied`, `expired`, `cancelled`, `done`, `aborted`, `ended`) or
    /// `active` (for handovers).
    pub async fn poll_or_wait(
        &self,
        daemon: &Arc<SharedDaemon>,
        session_id: u64,
        request_id: &str,
        wait_ms: u64,
    ) -> Result<ScreenRequestSnapshot> {
        let wait_deadline = (wait_ms > 0)
            .then(|| tokio::time::Instant::now() + Duration::from_millis(wait_ms.min(MAX_WAIT_MS)));

        loop {
            if activity::stop_active(daemon.activity.dir()) {
                let _ = self.end_handover(daemon, "panic stop", None, false).await;
                self.deny_all_for_stop(daemon);
            }
            self.expire_handover_if_due(daemon).await;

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

            if snap.status.is_terminal() || snap.status == RequestStatus::Active {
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

    /// Deny every pending request, signal any active step lease to abort, and end any active
    /// handover because panic `STOP` is engaged.
    pub fn deny_all_for_stop(&self, daemon: &SharedDaemon) {
        let (denied, clear_picker, ended_ev, dropped_guard) = {
            let mut st = self.lock();
            let clear_pk = st.issued_picker.take().is_some();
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
            if st.handover_starting {
                st.handover_start_cancel = true;
            }
            let mut ended_ev = None;
            let mut guard = None;
            if let Some(mut h) = st.active_handover.take() {
                guard = h.restore_guard.take();
                let elapsed_ms = h.started_at.elapsed().as_millis() as u64;
                let reason = "panic stop".to_string();
                let note = format!("Handover ended ({reason}); screen restored.");
                st.pending_handover_note.remove(&h.session_id);
                st.last_ended_handover.insert(h.session_id, reason.clone());
                if let Some(entry) = st.requests.get_mut(&h.request_id) {
                    entry.status = RequestStatus::Ended;
                    entry.lease_ms = Some(elapsed_ms);
                    entry.end_reason = Some(reason.clone());
                    entry.note = note.clone();
                    entry.notify.notify_waiters();
                }
                ended_ev = Some(HandoverEvent {
                    session_id: h.session_id,
                    request_id: h.request_id,
                    window_id: h.window_id,
                    state: HandoverEventState::Ended,
                    estimate_s: h.estimate_s,
                    reason: Some(reason),
                    note,
                });
            }
            if !denied.is_empty() || ended_ev.is_some() {
                self.sync_overlay_prompt(daemon, &st);
            }
            (denied, clear_pk, ended_ev, guard)
        };
        if clear_picker {
            daemon.activity.set_pending_picker(None);
        }
        for ev in &denied {
            daemon.events.publish_screen_event(ev);
        }
        if let Some(ev) = ended_ev {
            daemon.activity.set_active_lease(None);
            daemon.events.publish_handover_event(&ev);
        }
        drop(dropped_guard);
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
        let dropped_guard = {
            let mut st = self.lock();
            if let Some(abort) = st.approve_abort.take() {
                abort.abort();
            }
            if let Some(flag) = &st.lease_cancel {
                flag.store(true, Ordering::Release);
            }
            if st.handover_starting {
                st.handover_start_cancel = true;
            }
            for entry in st.requests.values_mut() {
                if entry.status == RequestStatus::Pending {
                    entry.status = RequestStatus::Cancelled;
                    entry.note = "Cancelled (daemon shutting down).".to_string();
                    entry.notify.notify_waiters();
                }
            }
            st.pending_by_session.clear();
            st.issued_picker = None;
            st.active_handover
                .take()
                .and_then(|mut h| h.restore_guard.take())
        };
        drop(dropped_guard);
        let sock = activity::approve_socket_path(state_dir, std::process::id());
        if std::fs::symlink_metadata(&sock).is_ok_and(|m| m.file_type().is_socket()) {
            let _ = std::fs::remove_file(&sock);
        }
    }
}

/// Best-effort desktop notification when a handover ends (suppressed in unit tests and when
/// activity publishing is disabled).
#[cfg(not(test))]
fn notify_handover_ended(daemon: &SharedDaemon, reason: &str, finished: bool) {
    if !daemon.activity.publishing() {
        return;
    }
    let msg = if finished {
        "Agent finished — your screen is back".to_string()
    } else {
        format!("Handover ended ({reason}) — your screen is back")
    };
    let _ = std::process::Command::new("notify-send")
        .args([
            "-a",
            "linux-desktop-mcp",
            "-h",
            "string:x-canonical-private-synchronous:linux-desktop-mcp-handover",
            &msg,
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

#[cfg(test)]
fn notify_handover_ended(_daemon: &SharedDaemon, _reason: &str, _finished: bool) {}

/// RAII guard ensuring `handover_starting` is always cleared even if `start_handover` panics or
/// its task is cancelled partway through.
struct StartingGuard {
    daemon: Arc<SharedDaemon>,
    armed: bool,
}

impl StartingGuard {
    fn new(daemon: Arc<SharedDaemon>) -> Self {
        Self {
            daemon,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartingGuard {
    fn drop(&mut self) {
        if self.armed {
            let mut st = self.daemon.screen_requests.lock();
            st.handover_starting = false;
            st.handover_starting_session = None;
            st.handover_start_cancel = false;
        }
    }
}

/// Focus the handover window, arm [`RestoreGuard`], transition the request to `Active`, and emit
/// `screen.handover` (`granted` or `offered`). Never moves the agent's window.
async fn start_handover(daemon: Arc<SharedDaemon>, request_id: String, user_offered: bool) {
    let mut starting_guard = StartingGuard::new(Arc::clone(&daemon));
    let (seed, initial_estimate_s) = {
        let st = daemon.screen_requests.lock();
        let Some(entry) = st.requests.get(&request_id) else {
            return;
        };
        if entry.status != RequestStatus::Approved || entry.kind != PromptKind::Handover {
            return;
        }
        (entry.seed.clone(), entry.estimate_s)
    };

    let mut fail_reason: Option<String> = None;
    let mut restore_guard: Option<RestoreGuard> = None;
    let mut preexisting_other_windows: HashSet<String> = HashSet::new();

    if let Err(err) = daemon.require_writable("desktop_request_screen").await {
        fail_reason = Some(format!("{err:#}"));
    }

    if fail_reason.is_none() {
        let windows_before = match daemon.backend.list_windows().await {
            Ok(ws) => ws,
            Err(err) => {
                fail_reason = Some(format!("Failed to list windows before handover: {err:#}"));
                Vec::new()
            }
        };

        if fail_reason.is_none() {
            preexisting_other_windows = windows_before
                .iter()
                .filter(|w| w.id != seed.window_id)
                .map(|w| w.id.clone())
                .collect();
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

            let target_now = windows_before.iter().find(|w| w.id == seed.window_id);
            let allowed = daemon.allowed_workspaces();
            if target_now.is_none() {
                fail_reason = Some(format!(
                    "Requested window `{}` ({}) closed before handover started",
                    seed.window_class, seed.window_id
                ));
            } else if !allowed.is_empty()
                && let Some(w) = target_now
                && !allowed.contains(&w.workspace)
            {
                fail_reason = Some(format!(
                    "Requested window `{}` moved to disallowed workspace {}",
                    w.class, w.workspace
                ));
            } else {
                // Arm restore guard BEFORE switching focus/workspace.
                restore_guard = Some(RestoreGuard::new(
                    Arc::clone(&daemon),
                    user_focused.map(|w| w.id),
                    user_workspace,
                    user_pointer,
                ));

                // Switch to the agent's workspace by focusing its window (never move the window).
                if let Err(err) = daemon.backend.focus_window(&seed.window_id).await {
                    fail_reason = Some(format!("Failed to focus `{}`: {err:#}", seed.window_class));
                } else {
                    let mut focused_ok = false;
                    for _ in 0..FOCUS_VERIFY_ATTEMPTS {
                        if activity::stop_active(daemon.activity.dir()) {
                            fail_reason = Some("panic stop".to_string());
                            break;
                        }
                        {
                            let st = daemon.screen_requests.lock();
                            if st.handover_start_cancel {
                                fail_reason = Some("cancelled before start".to_string());
                                break;
                            }
                            if st.disconnected_sessions.contains(&seed.session_id) {
                                fail_reason = Some("session disconnected".to_string());
                                break;
                            }
                        }
                        if daemon.backend.list_windows().await.ok().is_some_and(|ws| {
                            ws.iter().any(|w| w.id == seed.window_id && w.focused)
                        }) {
                            focused_ok = true;
                            break;
                        }
                        tokio::time::sleep(FOCUS_VERIFY_DELAY).await;
                    }
                    if fail_reason.is_none() && !focused_ok {
                        fail_reason =
                            Some(format!("Focusing `{}` did not take", seed.window_class));
                    }
                }
            }
        }
    }

    if fail_reason.is_none() {
        if activity::stop_active(daemon.activity.dir()) {
            fail_reason = Some("panic stop".to_string());
        } else {
            let st = daemon.screen_requests.lock();
            if st.handover_start_cancel {
                fail_reason = Some("cancelled before start".to_string());
            } else if st.disconnected_sessions.contains(&seed.session_id) {
                fail_reason = Some("session disconnected".to_string());
            }
        }
    }

    if let Some(why) = fail_reason {
        if let Some(mut guard) = restore_guard {
            guard.restore_now(None).await;
        }
        let ev = {
            let mut st = daemon.screen_requests.lock();
            st.handover_starting = false;
            st.handover_starting_session = None;
            st.handover_start_cancel = false;
            starting_guard.disarm();
            let note = format!("Handover could not start ({why}); screen restored.");
            if let Some(entry) = st.requests.get_mut(&request_id) {
                entry.status = RequestStatus::Ended;
                entry.end_reason = Some(why.clone());
                entry.note = note.clone();
                entry.notify.notify_waiters();
            }
            daemon.screen_requests.sync_overlay_prompt(&daemon, &st);
            HandoverEvent {
                session_id: seed.session_id,
                request_id,
                window_id: seed.window_id,
                state: HandoverEventState::Ended,
                estimate_s: initial_estimate_s,
                reason: Some(why),
                note,
            }
        };
        daemon.events.publish_handover_event(&ev);
        daemon.screen_requests.watcher_notify.notify_one();
        return;
    }

    let now_inst = tokio::time::Instant::now();
    let now_wall = activity::now_ms();
    let awaiting_estimate = user_offered || initial_estimate_s.is_none();
    let (estimate_s, estimate_expires_at, hard_ends_at, est_exp_wall, est_upd_wall, hard_wall) =
        if awaiting_estimate {
            let hard_dur = USER_OFFERED_ESTIMATE_TIMEOUT;
            let hard_wall = now_wall.saturating_add(hard_dur.as_millis() as u64);
            (
                None,
                now_inst + hard_dur,
                now_inst + hard_dur,
                hard_wall,
                None,
                hard_wall,
            )
        } else {
            let secs = initial_estimate_s
                .unwrap_or(60)
                .clamp(1, MAX_HANDOVER_ESTIMATE_S);
            let est_dur = Duration::from_secs(secs);
            let exp_inst = now_inst + est_dur;
            let hard_inst = exp_inst + HANDOVER_GRACE;
            let exp_wall = now_wall.saturating_add(est_dur.as_millis() as u64);
            let hard_wall = exp_wall.saturating_add(HANDOVER_GRACE.as_millis() as u64);
            (
                Some(secs),
                exp_inst,
                hard_inst,
                exp_wall,
                Some(now_wall),
                hard_wall,
            )
        };

    // Snapshot live compositor key bindings at handover start (StaticOnly for backends that
    // cannot enumerate bindings; LoadFailed fails closed on all uinput keys during handover).
    let bindings = match daemon.backend.key_bindings().await {
        Ok(Some(list)) => HandoverBindings::Live(Arc::new(list)),
        Ok(None) => HandoverBindings::StaticOnly,
        Err(err) => HandoverBindings::LoadFailed(format!("{err:#}")),
    };

    let active = ActiveHandover {
        request_id: request_id.clone(),
        session_id: seed.session_id,
        window_id: seed.window_id.clone(),
        window_class: seed.window_class.clone(),
        window_label: seed.window_class.clone(),
        window_workspace: seed.window_workspace.clone(),
        window_pid: seed.window_pid,
        preexisting_other_windows,
        bindings,
        started_at: now_inst,
        estimate_s,
        estimate_expires_at,
        hard_ends_at,
        estimate_expires_wall_ms: est_exp_wall,
        estimate_updated_wall_ms: est_upd_wall,
        hard_ends_wall_ms: hard_wall,
        awaiting_estimate,
        restore_guard,
    };
    let active_lease = active.to_active_lease();

    enum StartOutcome {
        Active(HandoverEvent, bool),
        Cancelled(Option<RestoreGuard>, HandoverEvent),
    }

    let outcome = {
        let mut st = daemon.screen_requests.lock();
        if st.handover_start_cancel || st.disconnected_sessions.contains(&seed.session_id) {
            let why = if st.disconnected_sessions.contains(&seed.session_id) {
                "session disconnected".to_string()
            } else {
                "cancelled before start".to_string()
            };
            st.handover_starting = false;
            st.handover_starting_session = None;
            st.handover_start_cancel = false;
            starting_guard.disarm();
            let mut active = active;
            let guard = active.restore_guard.take();
            let note = format!("Handover could not start ({why}); screen restored.");
            if let Some(entry) = st.requests.get_mut(&request_id) {
                entry.status = RequestStatus::Ended;
                entry.end_reason = Some(why.clone());
                entry.note = note.clone();
                entry.notify.notify_waiters();
            }
            daemon.screen_requests.sync_overlay_prompt(&daemon, &st);
            let ev = HandoverEvent {
                session_id: seed.session_id,
                request_id,
                window_id: seed.window_id,
                state: HandoverEventState::Ended,
                estimate_s: initial_estimate_s,
                reason: Some(why),
                note,
            };
            StartOutcome::Cancelled(guard, ev)
        } else {
            st.handover_starting = false;
            st.handover_starting_session = None;
            st.handover_start_cancel = false;
            starting_guard.disarm();
            st.last_ended_handover.remove(&seed.session_id);
            st.active_handover = Some(active);

            let (ev_state, note) = if awaiting_estimate {
                let offered_note = format!(
                    "Handover active for `{}` ({}) as `{request_id}`. Send `estimate_s` within {} s via desktop_request_screen {{\"request_id\": \"{request_id}\", \"estimate_s\": <seconds>}} (else the handover ends). Call with {{\"request_id\": \"{request_id}\", \"done\": true}} when finished.",
                    seed.window_class,
                    seed.window_id,
                    USER_OFFERED_ESTIMATE_TIMEOUT.as_secs()
                );
                st.pending_handover_note
                    .insert(seed.session_id, offered_note.clone());
                (HandoverEventState::Offered, offered_note)
            } else {
                let secs = estimate_s.unwrap_or(60);
                (
                    HandoverEventState::Granted,
                    format!(
                        "Handover active for `{}` ({}) (~{secs} s estimated). Use real input directly; update with {{\"request_id\": \"{request_id}\", \"estimate_s\": <seconds>}}, and end with {{\"request_id\": \"{request_id}\", \"done\": true}}.",
                        seed.window_class, seed.window_id
                    ),
                )
            };

            if let Some(entry) = st.requests.get_mut(&request_id) {
                entry.status = RequestStatus::Active;
                entry.estimate_s = estimate_s;
                entry.note = note.clone();
                entry.notify.notify_waiters();
            }
            daemon.screen_requests.sync_overlay_prompt(&daemon, &st);
            let start_w = !st.watcher_running;
            if start_w {
                st.watcher_running = true;
            }
            let ev = HandoverEvent {
                session_id: seed.session_id,
                request_id: request_id.clone(),
                window_id: seed.window_id.clone(),
                state: ev_state,
                estimate_s,
                reason: None,
                note,
            };
            StartOutcome::Active(ev, start_w)
        }
    };

    let (ev, start_watcher) = match outcome {
        StartOutcome::Active(ev, start_w) => (ev, start_w),
        StartOutcome::Cancelled(guard, ev) => {
            if let Some(mut g) = guard {
                g.restore_now(None).await;
            }
            daemon.events.publish_handover_event(&ev);
            daemon.screen_requests.watcher_notify.notify_one();
            return;
        }
    };

    daemon.activity.set_active_lease(Some(active_lease));
    daemon.events.publish_handover_event(&ev);
    if start_watcher {
        spawn_supervisor(
            Arc::clone(&daemon),
            Arc::clone(&daemon.screen_requests.watcher_notify),
        );
    } else {
        daemon.screen_requests.watcher_notify.notify_one();
    }
}

/// Supervisor loop: wakes on deadline expiry, handover estimate+grace expiry, panic `STOP`,
/// screen lock, or handover window close while any request, lease, or handover is active; exits
/// cleanly (0 Hz) when idle.
fn spawn_supervisor(daemon: Arc<SharedDaemon>, notify: Arc<Notify>) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        loop {
            if activity::stop_active(daemon.activity.dir()) {
                let _ = daemon
                    .screen_requests
                    .end_handover(&daemon, "panic stop", None, false)
                    .await;
                daemon.screen_requests.deny_all_for_stop(&daemon);
            }

            daemon.screen_requests.expire_picker_if_due(&daemon);

            // Monitor active handover end conditions (never pointer movement!).
            let active_info = daemon.screen_requests.active_handover();
            if let Some(info) = active_info {
                if daemon.lock_guard().check_unlocked().await.is_err() {
                    let _ = daemon
                        .screen_requests
                        .end_handover(&daemon, "session locked", None, false)
                        .await;
                } else {
                    daemon.screen_requests.expire_handover_if_due(&daemon).await;
                    if daemon.screen_requests.active_handover().is_some()
                        && let Ok(ws) = daemon.backend.list_windows().await
                    {
                        let allowed = daemon.allowed_workspaces();
                        match ws.iter().find(|w| w.id == info.window_id) {
                            None => {
                                let _ = daemon
                                    .screen_requests
                                    .end_handover(&daemon, "window closed", None, false)
                                    .await;
                            }
                            Some(w) if !allowed.is_empty() && !allowed.contains(&w.workspace) => {
                                let _ = daemon
                                    .screen_requests
                                    .end_handover(
                                        &daemon,
                                        "window moved to disallowed workspace",
                                        None,
                                        false,
                                    )
                                    .await;
                            }
                            Some(_) => {}
                        }
                    }
                }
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

/// Listen on `<state_dir>/approve-<pid>.sock` (`0600`, `SO_PEERCRED` same uid) for Allow/Deny/
/// Handover/Takeback messages from the overlay, notification handler, or `takeback` CLI.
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
                    Ok(dec) => match dec.decision.as_str() {
                        "allow" | "deny" | "handover" => {
                            match d.screen_requests.decide_action(
                                &d,
                                &dec.request_id,
                                &dec.decision,
                            ) {
                                Ok(status) => json!({"ok": true, "status": status}),
                                Err(err) => json!({"ok": false, "error": format!("{err:#}")}),
                            }
                        }
                        "offer_handover" => match (dec.session_id, dec.window_id.as_deref()) {
                            (Some(sid), Some(wid)) if !wid.is_empty() => {
                                match d
                                    .screen_requests
                                    .offer_handover(&d, sid, wid, dec.picker_token.as_deref())
                                    .await
                                {
                                    Ok(snap) => json!({
                                        "ok": true,
                                        "request_id": snap.request_id,
                                        "status": snap.status,
                                    }),
                                    Err(err) => json!({"ok": false, "error": format!("{err:#}")}),
                                }
                            }
                            _ => {
                                json!({"ok": false, "error": "offer_handover requires session_id and window_id"})
                            }
                        },
                        "open_picker" => match d.screen_requests.open_handover_picker(&d) {
                            Ok(count) => json!({
                                "ok": true,
                                "opened": count > 0,
                                "candidates": count,
                            }),
                            Err(err) => json!({"ok": false, "error": format!("{err:#}")}),
                        },
                        "close_picker" => {
                            d.screen_requests.close_handover_picker(&d);
                            json!({"ok": true})
                        }
                        "takeback" => {
                            match d
                                .screen_requests
                                .end_handover(&d, "user took back screen", None, false)
                                .await
                            {
                                Ok(Some(snap)) => json!({
                                    "ok": true,
                                    "ended": true,
                                    "request_id": snap.request_id,
                                    "status": snap.status,
                                }),
                                Ok(None) => json!({"ok": true, "ended": false}),
                                Err(err) => json!({"ok": false, "error": format!("{err:#}")}),
                            }
                        }
                        _ => {
                            json!({"ok": false, "error": "decision must be allow, deny, handover, offer_handover, open_picker, close_picker, or takeback"})
                        }
                    },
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

/// Send an [`ApprovalDecision`] synchronously to `approve-<daemon_pid>.sock` and parse its reply.
pub fn send_approval_decision(
    dir: &Path,
    daemon_pid: u32,
    msg: &ApprovalDecision,
) -> Result<Value> {
    let sock_path = activity::approve_socket_path(dir, daemon_pid);
    let mut stream = StdUnixStream::connect(&sock_path)
        .with_context(|| format!("Failed to connect to {}", sock_path.display()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut payload = serde_json::to_vec(msg)?;
    payload.push(b'\n');
    stream.write_all(&payload)?;
    stream.flush()?;
    let mut line = String::new();
    let mut reader = StdBufReader::new(stream);
    let _ = reader.read_line(&mut line);
    if line.trim().is_empty() {
        return Ok(json!({"ok": true}));
    }
    serde_json::from_str(line.trim()).context("Invalid JSON reply from approve socket")
}

/// Synchronous client helper used by the overlay (and notification fallback) to send an
/// Allow/Deny decision to the owning daemon over `approve-<daemon_pid>.sock`.
pub fn send_approval(dir: &Path, daemon_pid: u32, request_id: &str, allow: bool) -> Result<()> {
    let decision = if allow { "allow" } else { "deny" };
    send_prompt_action(dir, daemon_pid, request_id, decision)
}

/// Send `"allow"`, `"handover"`, or `"deny"` for `request_id` to `approve-<daemon_pid>.sock`.
pub fn send_prompt_action(
    dir: &Path,
    daemon_pid: u32,
    request_id: &str,
    decision: &str,
) -> Result<()> {
    let msg = ApprovalDecision {
        request_id: request_id.to_string(),
        decision: decision.to_string(),
        session_id: None,
        window_id: None,
        picker_token: None,
    };
    let _ = send_approval_decision(dir, daemon_pid, &msg)?;
    Ok(())
}

/// Send an overlay picker-card selection (`"offer_handover"`) to `approve-<daemon_pid>.sock`.
pub fn send_offer_handover(
    dir: &Path,
    daemon_pid: u32,
    session_id: u64,
    window_id: &str,
    picker_token: Option<&str>,
) -> Result<Value> {
    let msg = ApprovalDecision {
        request_id: String::new(),
        decision: "offer_handover".to_string(),
        session_id: Some(session_id),
        window_id: Some(window_id.to_string()),
        picker_token: picker_token.map(str::to_string),
    };
    send_approval_decision(dir, daemon_pid, &msg)
}

/// Ask every live daemon in `dir` that exposes `approve-<pid>.sock` to issue an in-memory
/// session-picker token and publish it to `state-<pid>.json` for the overlay.
/// Returns the total number of candidate sessions opened across live daemons. Never grants a
/// handover and never receives the issued tokens back.
pub fn send_open_picker_all(dir: &Path) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let msg = ApprovalDecision {
        request_id: String::new(),
        decision: "open_picker".to_string(),
        session_id: None,
        window_id: None,
        picker_token: None,
    };
    let mut total_candidates = 0usize;
    for entry in rd.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(pid) = name
            .strip_prefix("approve-")
            .and_then(|s| s.strip_suffix(".sock"))
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if !activity::pid_alive(pid) {
            continue;
        }
        if let Ok(reply) = send_approval_decision(dir, pid, &msg)
            && reply.get("ok").and_then(Value::as_bool) == Some(true)
        {
            total_candidates +=
                reply.get("candidates").and_then(Value::as_u64).unwrap_or(0) as usize;
        }
    }
    total_candidates
}

/// Tell one daemon to close its open session-picker offer (on Cancel or when a session on another
/// daemon was picked).
pub fn send_close_picker(dir: &Path, daemon_pid: u32) -> Result<()> {
    let msg = ApprovalDecision {
        request_id: String::new(),
        decision: "close_picker".to_string(),
        session_id: None,
        window_id: None,
        picker_token: None,
    };
    let _ = send_approval_decision(dir, daemon_pid, &msg)?;
    Ok(())
}

/// Send `"takeback"` to one daemon's `approve-<daemon_pid>.sock` (ends an active handover only).
pub fn send_takeback(dir: &Path, daemon_pid: u32) -> Result<bool> {
    let msg = ApprovalDecision {
        request_id: String::new(),
        decision: "takeback".to_string(),
        session_id: None,
        window_id: None,
        picker_token: None,
    };
    let reply = send_approval_decision(dir, daemon_pid, &msg)?;
    Ok(reply.get("ended").and_then(Value::as_bool).unwrap_or(false))
}

/// Send `"takeback"` to every live daemon in `dir` that exposes `approve-<pid>.sock`.
/// Returns how many daemons ended an active handover. Safe for anyone to call: never grants
/// anything and never touches step leases.
pub fn send_takeback_all(dir: &Path) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut ended = 0;
    for entry in rd.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(pid) = name
            .strip_prefix("approve-")
            .and_then(|s| s.strip_suffix(".sock"))
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if !activity::pid_alive(pid) {
            continue;
        }
        if send_takeback(dir, pid).unwrap_or(false) {
            ended += 1;
        }
    }
    ended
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

    /// Disarm without restoring (used when a nested gated step lease finishes after the enclosing
    /// handover already ended and is restoring the user's original window).
    pub fn disarm(&mut self) {
        self.restored = true;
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
        self.daemon.screen_requests.sync_active_lease(&self.daemon);
        self.restored = true;
        ok
    }
}

impl Drop for RestoreGuard {
    fn drop(&mut self) {
        if self.restored {
            return;
        }
        self.daemon.screen_requests.sync_active_lease(&self.daemon);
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
    let mut focused_restored = false;
    if let Some(win_id) = restore_window_id
        && daemon.backend.focus_window(win_id).await.is_ok()
    {
        focused_restored = true;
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

    // If the user's original window closed during a long handover (or there wasn't one), fall back
    // to focusing any surviving window on `restore_workspace` so the user's workspace still returns.
    if let Some(want_ws) = restore_workspace {
        let already_on_ws = daemon
            .backend
            .visible_workspaces()
            .await
            .ok()
            .flatten()
            .is_some_and(|vis| vis.iter().any(|v| v == want_ws));
        if (!focused_restored || !already_on_ws)
            && let Ok(ws) = daemon.backend.list_windows().await
            && let Some(fallback) = ws
                .iter()
                .find(|w| w.workspace == want_ws && Some(w.id.as_str()) != restore_window_id)
        {
            if daemon.backend.focus_window(&fallback.id).await.is_ok() {
                for _ in 0..FOCUS_VERIFY_ATTEMPTS {
                    if daemon
                        .backend
                        .visible_workspaces()
                        .await
                        .ok()
                        .flatten()
                        .is_none_or(|vis| vis.iter().any(|v| v == want_ws))
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            } else {
                ok = false;
            }
        } else if restore_window_id.is_some() && !focused_restored {
            ok = false;
        }
    } else if restore_window_id.is_some() && !focused_restored {
        ok = false;
    }

    if let Some((px, py)) = restore_pointer {
        match input {
            Some(inp) => {
                if inp.move_pointer_for_restore(daemon, px, py).await.is_err() {
                    ok = false;
                }
            }
            None => {
                let mut guard = daemon.input_lock.write().await;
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
    let mut input = daemon.input_lock.write().await;

    let nested_in_handover = {
        let mut st = daemon.screen_requests.lock();
        st.active_lease_id = Some(request_id.clone());
        st.lease_cancel = Some(Arc::clone(&cancel_flag));
        daemon.screen_requests.sync_overlay_prompt(&daemon, &st);
        st.active_handover.is_some()
    };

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
                    handover: false,
                    daemon_pid: std::process::id(),
                    estimate_updated_ms: None,
                    hard_ends_at_ms: None,
                    awaiting_estimate: false,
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
                lease_session.exec_tool(
                    &step.tool,
                    &step_args,
                    None,
                    &mut InputAccess::lent(&daemon, &mut input),
                    None,
                ),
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
                if cancel_flag.load(Ordering::Acquire)
                    || activity::stop_active(daemon.activity.dir())
                {
                    break;
                }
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

    // 5. Always restore user window, pointer, and visible workspace — EXCEPT when this was a
    // nested gated step lease whose enclosing handover already ended (e.g. user clicked Take back
    // mid-lease): in that case `end_handover` is waiting on `input_lock` to restore the user's
    // original window, so restoring `0xagent` here would steal the screen back to the agent.
    let outer_handover_ended =
        nested_in_handover && daemon.screen_requests.active_handover().is_none();
    let restored = if outer_handover_ended {
        if let Some(mut guard) = restore_guard {
            guard.disarm();
        }
        daemon.screen_requests.sync_active_lease(&daemon);
        false
    } else if let Some(mut guard) = restore_guard {
        guard.restore_now(Some(&mut input)).await;
        true
    } else {
        daemon.screen_requests.sync_active_lease(&daemon);
        false
    };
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
                if entry.handover_nudge {
                    entry.note.push_str(
                        " Hint: multiple screen requests for this window — next time, ask for a handover (desktop_request_screen with mode \"handover\", reason and estimate_s) if more real input is ahead.",
                    );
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
        move_log: Vec<(String, String)>,
        key_bindings:
            std::result::Result<Option<Vec<crate::input::uinput::CompositorBinding>>, String>,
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
                move_log: Vec::new(),
                key_bindings: Ok(None),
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

        async fn key_bindings(
            &self,
        ) -> Result<Option<Vec<crate::input::uinput::CompositorBinding>>> {
            match &self.state.lock().unwrap().key_bindings {
                Ok(v) => Ok(v.clone()),
                Err(msg) => bail!("{msg}"),
            }
        }

        async fn move_window_to_workspace(&self, window_id: &str, workspace: &str) -> Result<bool> {
            let mut st = self.state.lock().unwrap();
            st.move_log
                .push((window_id.to_string(), workspace.to_string()));
            if let Some(w) = st.windows.iter_mut().find(|w| w.id == window_id) {
                w.workspace = workspace.to_string();
                return Ok(true);
            }
            Ok(false)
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
            full_value: None,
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
            full_value: None,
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
            handover: false,
            daemon_pid: std::process::id(),
            estimate_updated_ms: None,
            hard_ends_at_ms: None,
            awaiting_estimate: false,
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

    struct ToggleLockProbe(std::sync::atomic::AtomicBool);

    #[async_trait]
    impl crate::session_lock::LockProbe for ToggleLockProbe {
        async fn probe(&self) -> crate::session_lock::LockState {
            if self.0.load(Ordering::Acquire) {
                crate::session_lock::LockState::Locked
            } else {
                crate::session_lock::LockState::Unlocked
            }
        }
    }

    async fn wait_for_approve_sock(dir: &Path) {
        let sock = activity::approve_socket_path(dir, std::process::id());
        for _ in 0..100 {
            if sock.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("approve socket was not bound at {}", sock.display());
    }

    async fn wait_for_handover_active(daemon: &SharedDaemon) {
        for _ in 0..100 {
            if daemon.screen_requests.active_handover().is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("handover did not become active");
    }

    async fn wait_for_handover_ended(daemon: &SharedDaemon) {
        for _ in 0..100 {
            if daemon.screen_requests.active_handover().is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("handover did not end");
    }

    #[tokio::test]
    async fn handover_validation_rejects_missing_estimate_steps_disallowed_ws_and_huge_estimate() {
        let dir = tmp_state_dir("ho-validate");
        let (backend, _mock) = LeaseMockBackend::new();
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.set_allowed_workspaces(vec!["9".into()]);
        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");

        // Missing estimate_s
        let missing_est = call_tool(
            &mut s1,
            "desktop_request_screen",
            json!({"mode": "handover", "window_id": "0xagent", "reason": "web editor"}),
        )
        .await;
        assert_eq!(missing_est["isError"], true);
        assert!(result_text(&missing_est).contains("estimate_s"));

        // steps given with mode: "handover"
        let with_steps = call_tool(
            &mut s1,
            "desktop_request_screen",
            json!({
                "mode": "handover",
                "window_id": "0xagent",
                "reason": "web editor",
                "estimate_s": 60,
                "steps": [{"tool": "desktop_press", "args": {"x": 10, "y": 10}}]
            }),
        )
        .await;
        assert_eq!(with_steps["isError"], true);
        assert!(result_text(&with_steps).contains("steps"));

        // Disallowed workspace (0xuser is on ws 1, only 9 allowed)
        let bad_ws = call_tool(
            &mut s1,
            "desktop_request_screen",
            json!({
                "mode": "handover",
                "window_id": "0xuser",
                "reason": "wrong workspace",
                "estimate_s": 60
            }),
        )
        .await;
        assert_eq!(bad_ws["isError"], true);
        assert!(result_text(&bad_ws).contains("allowed:"));

        // estimate_s > 1800
        let too_big = call_tool(
            &mut s1,
            "desktop_request_screen",
            json!({
                "mode": "handover",
                "window_id": "0xagent",
                "reason": "too long",
                "estimate_s": 1801
            }),
        )
        .await;
        assert_eq!(too_big["isError"], true);
        assert!(result_text(&too_big).contains("1800"));

        // estimate_s <= 0
        let zero = call_tool(
            &mut s1,
            "desktop_request_screen",
            json!({
                "mode": "handover",
                "window_id": "0xagent",
                "reason": "zero",
                "estimate_s": 0
            }),
        )
        .await;
        assert_eq!(zero["isError"], true);

        // Valid handover request -> pending with Handover kind
        let ok = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "mode": "handover",
                    "window_id": "0xagent",
                    "reason": "multi-step form",
                    "estimate_s": 120
                }),
            )
            .await,
        );
        assert_eq!(ok["status"], "pending");
        assert_eq!(ok["mode"], "handover");
        assert_eq!(ok["estimate_s"], 120);

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handover_grant_via_socket_confinement_pointer_movement_and_done_restore() {
        let dir = tmp_state_dir("ho-grant-done");
        let (backend, mock) = LeaseMockBackend::new();
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_allowed_workspaces(vec!["9".into()]);
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(Arc::clone(&cursor_arc)),
        });

        let mut s1 = ClientSession::new(Arc::clone(&daemon), "owner");
        let mut s2 = ClientSession::new(Arc::clone(&daemon), "other");

        let created = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "mode": "handover",
                    "window_id": "0xagent",
                    "reason": "edit web form",
                    "estimate_s": 120
                }),
            )
            .await,
        );
        let req_id = created["request_id"].as_str().unwrap().to_string();
        assert_eq!(created["status"], "pending");

        // Approve as handover via the real approve-<pid>.sock.
        wait_for_approve_sock(&dir).await;
        let dir_c = dir.clone();
        let rid_c = req_id.clone();
        tokio::task::spawn_blocking(move || {
            send_prompt_action(&dir_c, std::process::id(), &rid_c, "handover").unwrap();
        })
        .await
        .unwrap();

        let active = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": req_id, "wait_ms": 5000}),
            )
            .await,
        );
        assert_eq!(active["status"], "active", "{active}");
        assert_eq!(active["mode"], "handover");

        // Screen switched to agent's workspace (9); agent's window was NEVER moved.
        {
            let st = mock.lock().unwrap();
            assert_eq!(st.focus_log, vec!["0xagent"]);
            assert_eq!(st.visible_workspaces, vec!["9"]);
            assert!(st.move_log.is_empty(), "window must never be moved");
        }

        // Owning session real input inside 0xagent passes without a screen request.
        let click_ok = call_tool(
            &mut s1,
            "desktop_press",
            json!({"x": 200, "y": 150, "observe": "none"}),
        )
        .await;
        assert_ne!(click_ok["isError"], true, "{click_ok}");

        // Moving the mouse does NOT end a handover!
        *cursor_arc.lock().unwrap() = (420, 310);
        let hk_ok = call_tool(
            &mut s1,
            "desktop_hotkey",
            json!({"keys": ["a"], "observe": "none"}),
        )
        .await;
        assert_ne!(hk_ok["isError"], true, "{hk_ok}");
        assert!(daemon.screen_requests.active_handover().is_some());

        // Confinement: owning session clicking outside 0xagent (800x600) is refused.
        let outside = call_tool(
            &mut s1,
            "desktop_press",
            json!({"x": 950, "y": 100, "observe": "none"}),
        )
        .await;
        assert_eq!(outside["isError"], true);
        assert!(result_text(&outside).contains("outside handover window"));

        // Confinement: owning session focusing another window is refused.
        let focus_other = call_tool(
            &mut s1,
            "desktop_focus",
            json!({"window_id": "0xuser", "observe": "none"}),
        )
        .await;
        assert_eq!(focus_other["isError"], true);

        // Another session attempting real input during s1's handover is refused.
        let other_click = call_tool(
            &mut s2,
            "desktop_press",
            json!({"x": 100, "y": 100, "observe": "none"}),
        )
        .await;
        assert_eq!(other_click["isError"], true);
        assert!(
            result_text(&other_click).contains("another session has an active screen handover"),
            "{other_click}"
        );

        // Agent ends handover with done: true -> restores user's window, workspace, and pointer.
        let ended = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": req_id, "done": true}),
            )
            .await,
        );
        assert_eq!(ended["status"], "ended", "{ended}");
        assert_eq!(ended["reason"], "agent finished");
        {
            let st = mock.lock().unwrap();
            assert_eq!(st.focus_log, vec!["0xagent", "0xuser"]);
            assert_eq!(st.visible_workspaces, vec!["1"]);
            assert!(st.windows.iter().any(|w| w.id == "0xuser" && w.focused));
            assert_eq!(*st.cursor.lock().unwrap(), (900, 500));
            assert!(st.move_log.is_empty());
        }

        // Next real-input call gets `Input blocked: handover ended (...)`.
        let after = call_tool(
            &mut s1,
            "desktop_hotkey",
            json!({"keys": ["a"], "observe": "none"}),
        )
        .await;
        assert_eq!(after["isError"], true);
        assert!(
            result_text(&after).contains("Input blocked: handover ended (agent finished)"),
            "{after}"
        );

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn handover_estimate_update_grace_and_exact_15s_expiry() {
        let dir = tmp_state_dir("ho-grace");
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
                    "mode": "handover",
                    "window_id": "0xagent",
                    "reason": "long form",
                    "estimate_s": 30
                }),
            )
            .await,
        );
        let req_id = created["request_id"].as_str().unwrap().to_string();
        daemon
            .screen_requests
            .decide_action(&daemon, &req_id, "handover")
            .unwrap();
        wait_for_handover_active(&daemon).await;

        // Replace remaining time with 10 s after 20 s have elapsed.
        tokio::time::advance(Duration::from_secs(20)).await;
        assert!(daemon.screen_requests.active_handover().is_some());
        let upd1 = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": req_id, "estimate_s": 10}),
            )
            .await,
        );
        assert_eq!(upd1["status"], "active");
        assert_eq!(upd1["estimate_s"], 10);

        // Advance 15 s (10 s estimate + 5 s into the 15 s grace): still active!
        tokio::time::advance(Duration::from_secs(15)).await;
        assert!(
            daemon.screen_requests.active_handover().is_some(),
            "must stay active inside 15 s grace"
        );

        // Update inside the grace keeps it alive for another 10 s + 15 s grace!
        let upd2 = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": req_id, "estimate_s": 10}),
            )
            .await,
        );
        assert_eq!(upd2["status"], "active");

        // Advance 10 s (estimate expires) + 14 s (1 s before grace ends): still active!
        tokio::time::advance(Duration::from_secs(24)).await;
        assert!(
            daemon.screen_requests.active_handover().is_some(),
            "must still be active at estimate + 14 s"
        );

        // Advance 1 more second (exactly estimate + HANDOVER_GRACE = 15 s): ends with "estimate passed"!
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        let ended = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": req_id}),
            )
            .await,
        );
        assert_eq!(ended["status"], "ended", "{ended}");
        assert_eq!(ended["reason"], "estimate passed");
        // Restored user window, workspace, and pointer.
        {
            let st = mock.lock().unwrap();
            assert_eq!(st.visible_workspaces, vec!["1"]);
            assert!(st.windows.iter().any(|w| w.id == "0xuser" && w.focused));
            assert_eq!(*st.cursor.lock().unwrap(), (900, 500));
        }

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handover_ends_and_restores_on_takeback_stop_lock_disconnect_and_window_close() {
        let dir = tmp_state_dir("ho-end-paths");
        let (backend, mock) = LeaseMockBackend::new();
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let lock_probe = Arc::new(ToggleLockProbe(AtomicBool::new(false)));
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_lock_guard(crate::session_lock::SessionLockGuard::with_probe(
            lock_probe.clone(),
            Duration::ZERO,
        ));
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(Arc::clone(&cursor_arc)),
        });

        let assert_restored = |mock: &Arc<Mutex<LeaseMockState>>, label: &str| {
            let st = mock.lock().unwrap();
            assert_eq!(st.visible_workspaces, vec!["1"], "{label}");
            assert!(
                st.windows.iter().any(|w| w.id == "0xuser" && w.focused),
                "{label}"
            );
            assert_eq!(*st.cursor.lock().unwrap(), (900, 500), "{label}");
            assert!(st.move_log.is_empty(), "{label}");
        };

        async fn start_ho(s: &mut ClientSession, d: &Arc<SharedDaemon>) -> String {
            let c = result_json(
                &call_tool(
                    s,
                    "desktop_request_screen",
                    json!({"mode": "handover", "window_id": "0xagent", "reason": "work", "estimate_s": 60}),
                )
                .await,
            );
            let rid = c["request_id"].as_str().unwrap().to_string();
            d.screen_requests
                .decide_action(d, &rid, "handover")
                .unwrap();
            wait_for_handover_active(d).await;
            rid
        }

        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");

        // 1. Take back via CLI (`send_takeback_all`)
        let rid1 = start_ho(&mut s1, &daemon).await;
        wait_for_approve_sock(&dir).await;
        let dir_c = dir.clone();
        let count = tokio::task::spawn_blocking(move || send_takeback_all(&dir_c))
            .await
            .unwrap();
        assert_eq!(count, 1);
        wait_for_handover_ended(&daemon).await;
        assert_eq!(
            daemon.screen_requests.get_snapshot(&rid1).unwrap().status,
            RequestStatus::Ended
        );
        assert_restored(&mock, "takeback CLI");

        // 2. Take back button (`send_takeback`)
        let rid2 = start_ho(&mut s1, &daemon).await;
        let dir_c = dir.clone();
        let ended_btn =
            tokio::task::spawn_blocking(move || send_takeback(&dir_c, std::process::id()).unwrap())
                .await
                .unwrap();
        assert!(ended_btn);
        wait_for_handover_ended(&daemon).await;
        assert_eq!(
            daemon.screen_requests.get_snapshot(&rid2).unwrap().status,
            RequestStatus::Ended
        );
        assert_restored(&mock, "takeback button");

        // 3. Panic stop
        let rid3 = start_ho(&mut s1, &daemon).await;
        activity::engage_stop(&dir).unwrap();
        wait_for_handover_ended(&daemon).await;
        assert_eq!(
            daemon
                .screen_requests
                .get_snapshot(&rid3)
                .unwrap()
                .end_reason
                .as_deref(),
            Some("panic stop")
        );
        assert_restored(&mock, "panic stop");
        activity::release_stop(&dir).unwrap();

        // 4. Screen lock
        let rid4 = start_ho(&mut s1, &daemon).await;
        lock_probe.0.store(true, Ordering::Release);
        wait_for_handover_ended(&daemon).await;
        assert_eq!(
            daemon
                .screen_requests
                .get_snapshot(&rid4)
                .unwrap()
                .end_reason
                .as_deref(),
            Some("session locked")
        );
        assert_restored(&mock, "screen lock");
        lock_probe.0.store(false, Ordering::Release);

        // 5. Owning session disconnect (Drop)
        {
            let mut ephemeral = ClientSession::new(Arc::clone(&daemon), "ephemeral");
            let _rid5 = start_ho(&mut ephemeral, &daemon).await;
            drop(ephemeral);
        }
        wait_for_handover_ended(&daemon).await;
        // Wait briefly for Drop restore task to complete.
        for _ in 0..50 {
            if *mock.lock().unwrap().cursor.lock().unwrap() == (900, 500)
                && mock.lock().unwrap().visible_workspaces == vec!["1"]
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_restored(&mock, "session disconnect");

        // 6. Handover window closes
        let rid6 = start_ho(&mut s1, &daemon).await;
        mock.lock().unwrap().windows.retain(|w| w.id != "0xagent");
        wait_for_handover_ended(&daemon).await;
        assert_eq!(
            daemon
                .screen_requests
                .get_snapshot(&rid6)
                .unwrap()
                .end_reason
                .as_deref(),
            Some("window closed")
        );
        assert_restored(&mock, "window closed");

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn confirm_before_still_refuses_gated_click_during_handover() {
        let dir = tmp_state_dir("ho-confirm-gate");
        let (backend, mock) = LeaseMockBackend::new();
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_confirm_before("Publish|Save|Post");
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(cursor_arc),
        });

        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");
        s1.window_key = Some("0xagent".into());
        s1.elements = ElementMap::from_elements(vec![
            UiElement {
                id: "e1".into(),
                bus: String::new(),
                path: String::new(),
                role: "push button".into(),
                name: "Next".into(),
                rect: Rect::new(100, 100, 80, 30),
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
                full_value: None,
            },
            UiElement {
                id: "e2".into(),
                bus: String::new(),
                path: String::new(),
                role: "push button".into(),
                name: "Publish".into(),
                rect: Rect::new(200, 100, 80, 30),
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
                full_value: None,
            },
        ]);
        s1.shown_ids.insert("e1".into());
        s1.shown_ids.insert("e2".into());

        // Start handover on 0xagent.
        let ho = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"mode": "handover", "window_id": "0xagent", "reason": "finish upload", "estimate_s": 120}),
            )
            .await,
        );
        let ho_id = ho["request_id"].as_str().unwrap().to_string();
        daemon
            .screen_requests
            .decide_action(&daemon, &ho_id, "handover")
            .unwrap();
        wait_for_handover_active(&daemon).await;

        // Non-gated click passes during handover.
        let next_res = call_tool(
            &mut s1,
            "desktop_press",
            json!({"element_id": "e1", "pointer": true, "observe": "none"}),
        )
        .await;
        assert_ne!(next_res["isError"], true, "{next_res}");

        // Gated click ("Publish") is STILL refused during handover!
        let pub_res = call_tool(
            &mut s1,
            "desktop_press",
            json!({"element_id": "e2", "pointer": true, "observe": "none"}),
        )
        .await;
        assert_eq!(pub_res["isError"], true, "{pub_res}");
        assert!(
            result_text(&pub_res).contains("Clicking `Publish` needs the user's approval first"),
            "{pub_res}"
        );

        // Requesting a 1-step approval for Publish during the handover succeeds & runs when approved.
        let gate_req = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "window_id": "0xagent",
                    "reason": "click Publish",
                    "steps": [{"tool": "desktop_press", "args": {"element_id": "e2"}}]
                }),
            )
            .await,
        );
        let gate_id = gate_req["request_id"].as_str().unwrap().to_string();
        assert_eq!(gate_req["status"], "pending");

        // While the gated request is pending, real input is blocked even for the handover owner!
        let blocked = call_tool(
            &mut s1,
            "desktop_press",
            json!({"element_id": "e1", "pointer": true, "observe": "none"}),
        )
        .await;
        assert_eq!(blocked["isError"], true);
        assert!(result_text(&blocked).contains("screen request is waiting for the user"));

        // Approve the 1-step gated request -> Publish runs, and handover stays active afterwards!
        daemon
            .screen_requests
            .decide(&daemon, &gate_id, true)
            .unwrap();
        let gate_done = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": gate_id, "wait_ms": 5000}),
            )
            .await,
        );
        assert_eq!(gate_done["status"], "done", "{gate_done}");
        assert!(
            daemon.screen_requests.active_handover().is_some(),
            "handover should remain active after gated 1-step lease"
        );
        assert!(
            activity::aggregate(&dir)
                .active_lease
                .is_some_and(|l| l.handover),
            "handover badge should be restored after gated 1-step lease"
        );

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn user_offered_handover_without_estimate_ends_after_20s_and_cli_never_grants() {
        let dir = tmp_state_dir("ho-offered-20s");
        let (backend, mock) = LeaseMockBackend::new();
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(cursor_arc),
        });
        let mut s1 = ClientSession::new(Arc::clone(&daemon), "saathi");
        s1.window_key = Some("0xagent".into());
        s1.publish_handover_candidate(Some(&mock.lock().unwrap().windows));

        // Running the `handover` CLI helper only asks the daemon to open the picker; it NEVER grants!
        let opened = daemon
            .screen_requests
            .open_handover_picker(&daemon)
            .unwrap();
        assert_eq!(opened, 1);
        let token = daemon.screen_requests.issued_picker_token().unwrap();
        assert!(daemon.screen_requests.active_handover().is_none());
        assert!(mock.lock().unwrap().focus_log.is_empty());
        tokio::time::advance(MIN_PICKER_DISPLAY).await;

        // Only the overlay click (`offer_handover`) with the daemon-issued picker token grants it.
        let offered = daemon
            .screen_requests
            .offer_handover(&daemon, s1.session_id(), "0xagent", Some(&token))
            .await
            .unwrap();
        assert!(daemon.screen_requests.issued_picker_token().is_none());
        assert_eq!(offered.status, RequestStatus::Active);
        assert!(daemon.screen_requests.active_handover().is_some());

        // Owning session receives the note asking for estimate_s within 20 s on its next tool call.
        let next_res = call_tool(&mut s1, "desktop_list_windows", json!({})).await;
        let combined: String = next_res["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            combined.contains("estimate_s") && combined.contains("20 s"),
            "{combined}"
        );

        // At 19 s: still active.
        tokio::time::advance(Duration::from_secs(19)).await;
        assert!(daemon.screen_requests.active_handover().is_some());

        // At 20 s without an estimate: ends and restores!
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        let snap = daemon
            .screen_requests
            .get_snapshot(&offered.request_id)
            .unwrap();
        assert_eq!(snap.status, RequestStatus::Ended);
        assert_eq!(snap.end_reason.as_deref(), Some("no estimate received"));
        assert_eq!(mock.lock().unwrap().visible_workspaces, vec!["1"]);
        assert_eq!(*mock.lock().unwrap().cursor.lock().unwrap(), (900, 500));

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn escalation_radio_hint_and_repetition_nudge_after_two_step_requests() {
        let dir = tmp_state_dir("ho-escalation");
        let (backend, mock) = LeaseMockBackend::new();
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(cursor_arc),
        });
        let mut fake = FakeAtspi::default();
        fake.nodes.insert(
            "/radio/public".into(),
            FakeAtspiNode {
                actions: vec!["click".into()],
                action_succeeds: true,
                checked: Some(false),
                ..Default::default()
            },
        );
        daemon.set_fake_atspi(fake);

        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");
        s1.window_key = Some("0xagent".into());
        s1.elements = ElementMap::from_elements(vec![UiElement {
            id: "e1".into(),
            bus: ":1.9".into(),
            path: "/radio/public".into(),
            role: "radio button".into(),
            name: "Public".into(),
            rect: Rect::new(40, 40, 20, 20),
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
            full_value: None,
        }]);
        s1.shown_ids.insert("e1".into());

        // 1. Background radio press that does not take returns handover hint on hidden window.
        let radio_bg = call_tool(
            &mut s1,
            "desktop_press",
            json!({"element_id": "e1", "pointer": false, "action_settle_ms": 0, "observe": "none"}),
        )
        .await;
        assert_eq!(radio_bg["isError"], true, "{radio_bg}");
        let msg = result_text(&radio_bg);
        assert!(
            msg.contains("desktop_request_screen") && msg.contains("handover"),
            "{msg}"
        );

        // Auto mode on hidden workspace also returns the handover hint.
        let radio_auto = call_tool(
            &mut s1,
            "desktop_press",
            json!({"element_id": "e1", "action_settle_ms": 0, "observe": "none"}),
        )
        .await;
        assert_eq!(radio_auto["isError"], true, "{radio_auto}");
        let msg_auto = result_text(&radio_auto);
        assert!(
            msg_auto.contains("hidden workspace 9") && msg_auto.contains("handover"),
            "{msg_auto}"
        );

        // 2. Repetition nudge: 2 approved step requests for 0xagent within 5 minutes ->
        //    2nd lease result carries the handover hint; 3rd card carries Let it finish!
        let r1 = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "window_id": "0xagent",
                    "reason": "step 1",
                    "steps": [{"tool": "desktop_hotkey", "args": {"keys": ["a"]}}]
                }),
            )
            .await,
        );
        let id1 = r1["request_id"].as_str().unwrap().to_string();
        assert!(
            !activity::aggregate(&dir)
                .pending_prompt
                .unwrap()
                .offer_handover
        );
        daemon.screen_requests.decide(&daemon, &id1, true).unwrap();
        let done1 = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": id1, "wait_ms": 5000}),
            )
            .await,
        );
        assert_eq!(done1["status"], "done");
        assert!(
            !done1["note"].as_str().unwrap().contains("handover"),
            "1st lease should not nudge yet: {done1}"
        );

        let r2 = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "window_id": "0xagent",
                    "reason": "step 2",
                    "steps": [{"tool": "desktop_hotkey", "args": {"keys": ["b"]}}]
                }),
            )
            .await,
        );
        let id2 = r2["request_id"].as_str().unwrap().to_string();
        assert!(
            !activity::aggregate(&dir)
                .pending_prompt
                .unwrap()
                .offer_handover
        );
        daemon.screen_requests.decide(&daemon, &id2, true).unwrap();
        let done2 = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"request_id": id2, "wait_ms": 5000}),
            )
            .await,
        );
        assert_eq!(done2["status"], "done");
        assert!(
            done2["note"].as_str().unwrap().contains("handover"),
            "2nd approved lease must carry handover hint: {done2}"
        );

        // 3rd step request (without estimate_s) carries offer_handover = true ("Let it finish").
        let r3 = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "window_id": "0xagent",
                    "reason": "step 3",
                    "steps": [{"tool": "desktop_hotkey", "args": {"keys": ["c"]}}]
                }),
            )
            .await,
        );
        let id3 = r3["request_id"].as_str().unwrap().to_string();
        assert!(
            activity::aggregate(&dir)
                .pending_prompt
                .unwrap()
                .offer_handover,
            "3rd step card must carry Let it finish"
        );
        let _ = call_tool(
            &mut s1,
            "desktop_request_screen",
            json!({"request_id": id3, "cancel": true}),
        )
        .await;

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handover_events_reach_owning_session_only() {
        let dir = tmp_state_dir("ho-events");
        let (backend, mock) = LeaseMockBackend::new();
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(cursor_arc),
        });

        let mut s1 = ClientSession::new(Arc::clone(&daemon), "owner");
        let s2 = ClientSession::new(Arc::clone(&daemon), "bystander");
        daemon
            .events
            .subscribe(&daemon, s1.session_id(), &["screen".into()]);
        daemon
            .events
            .subscribe(&daemon, s2.session_id(), &["screen".into()]);
        let ch1 = s1.event_channel.clone().unwrap();
        let ch2 = s2.event_channel.clone().unwrap();

        let next_handover = |ch: Arc<super::super::events::SessionEventChannel>| async move {
            loop {
                let ev = tokio::time::timeout(Duration::from_secs(2), ch.next())
                    .await
                    .expect("timed out waiting for event")
                    .expect("channel closed");
                if ev["params"]["type"] == "screen.handover" {
                    return ev;
                }
            }
        };

        // 1. Agent-requested handover: granted -> estimate -> ended.
        let r1 = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"mode": "handover", "window_id": "0xagent", "reason": "task", "estimate_s": 60}),
            )
            .await,
        );
        let id1 = r1["request_id"].as_str().unwrap().to_string();
        daemon
            .screen_requests
            .decide_action(&daemon, &id1, "handover")
            .unwrap();
        let ev_granted = next_handover(Arc::clone(&ch1)).await;
        assert_eq!(ev_granted["params"]["state"], "granted");
        assert_eq!(ev_granted["params"]["request_id"], id1);

        let _ = call_tool(
            &mut s1,
            "desktop_request_screen",
            json!({"request_id": id1, "estimate_s": 90}),
        )
        .await;
        let ev_est = next_handover(Arc::clone(&ch1)).await;
        assert_eq!(ev_est["params"]["state"], "estimate");
        assert_eq!(ev_est["params"]["estimate_s"], 90);

        let _ = call_tool(
            &mut s1,
            "desktop_request_screen",
            json!({"request_id": id1, "done": true}),
        )
        .await;
        let ev_ended = next_handover(Arc::clone(&ch1)).await;
        assert_eq!(ev_ended["params"]["state"], "ended");
        assert_eq!(ev_ended["params"]["reason"], "agent finished");

        // 2. User-offered handover: offered -> ended.
        s1.window_key = Some("0xagent".into());
        s1.publish_handover_candidate(Some(&mock.lock().unwrap().windows));
        assert_eq!(
            daemon
                .screen_requests
                .open_handover_picker(&daemon)
                .unwrap(),
            1
        );
        let tok = daemon.screen_requests.issued_picker_token().unwrap();
        tokio::time::sleep(MIN_PICKER_DISPLAY).await;
        let off = daemon
            .screen_requests
            .offer_handover(&daemon, s1.session_id(), "0xagent", Some(&tok))
            .await
            .unwrap();
        let ev_offered = next_handover(Arc::clone(&ch1)).await;
        assert_eq!(ev_offered["params"]["state"], "offered");
        assert_eq!(ev_offered["params"]["request_id"], off.request_id);

        let _ = daemon
            .screen_requests
            .end_handover(&daemon, "user took back screen", None, false)
            .await;
        let ev_ended2 = next_handover(Arc::clone(&ch1)).await;
        assert_eq!(ev_ended2["params"]["state"], "ended");

        // Bystander session s2 must NEVER receive any of s1's handover events.
        let s2_got = tokio::time::timeout(Duration::from_millis(80), ch2.next()).await;
        assert!(s2_got.is_err(), "bystander received event: {s2_got:?}");

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handover_blocks_compositor_shortcuts_across_hotkey_type_and_batch() {
        let dir = tmp_state_dir("ho-shortcuts");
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

        let ho = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"mode": "handover", "window_id": "0xagent", "reason": "drive editor", "estimate_s": 60}),
            )
            .await,
        );
        let ho_id = ho["request_id"].as_str().unwrap().to_string();
        daemon
            .screen_requests
            .decide_action(&daemon, &ho_id, "handover")
            .unwrap();
        wait_for_handover_active(&daemon).await;

        // Super/Meta and compositor chords refused in desktop_hotkey.
        for keys in [
            json!(["super", "1"]),
            json!(["Meta", "Return"]),
            json!(["rsuper", "shift", "e"]),
            json!(["alt", "tab"]),
            json!(["ctrl", "alt", "f2"]),
            json!(["printscreen"]),
        ] {
            let res = call_tool(
                &mut s1,
                "desktop_hotkey",
                json!({"keys": keys, "observe": "none"}),
            )
            .await;
            assert_eq!(res["isError"], true, "keys={keys}: {res}");
            assert!(
                result_text(&res).contains("not allowed during a handover"),
                "keys={keys}: {res}"
            );
        }

        // Sneaky bypass via desktop_type paste_keys is also refused before touching uinput.
        let type_bypass = call_tool(
            &mut s1,
            "desktop_type",
            json!({"text": "x", "use_clipboard": true, "paste_keys": ["super", "1"], "observe": "none"}),
        )
        .await;
        assert_eq!(type_bypass["isError"], true, "{type_bypass}");
        assert!(
            result_text(&type_bypass).contains("not allowed during a handover"),
            "{type_bypass}"
        );
        assert!(daemon.fake_uinput_log().is_empty());

        // Batch stops on a forbidden hotkey after running an allowed one.
        let batch_res = call_tool(
            &mut s1,
            "desktop_batch",
            json!({
                "observe": "none",
                "actions": [
                    {"tool": "desktop_hotkey", "args": {"keys": ["ctrl", "c"]}},
                    {"tool": "desktop_hotkey", "args": {"keys": ["super", "2"]}}
                ]
            }),
        )
        .await;
        assert_eq!(batch_res["isError"], true, "{batch_res}");
        assert!(result_text(&batch_res).contains("not allowed during a handover"));
        assert_eq!(daemon.fake_uinput_log(), vec!["hotkey:ctrl+c"]);

        // Normal app shortcut still works.
        let ok_res = call_tool(
            &mut s1,
            "desktop_hotkey",
            json!({"keys": ["ctrl", "s"], "observe": "none"}),
        )
        .await;
        assert_ne!(ok_res["isError"], true, "{ok_res}");
        assert_eq!(
            daemon.fake_uinput_log(),
            vec!["hotkey:ctrl+c", "hotkey:ctrl+s"]
        );

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn offer_handover_requires_daemon_issued_single_use_token_and_rejects_forged_files() {
        let dir = tmp_state_dir("ho-picker-auth");
        let (backend, mock) = LeaseMockBackend::new();
        {
            let mut m = mock.lock().unwrap();
            m.windows.push(WindowInfo {
                id: "0xagent2".into(),
                title: "Other Agent App".into(),
                class: "gedit".into(),
                workspace: "9".into(),
                pid: Some(901),
                rect: Rect::new(820, 0, 600, 500),
                focused: false,
            });
        }
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(cursor_arc),
        });

        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent1");
        s1.window_key = Some("0xagent".into());
        s1.publish_handover_candidate(Some(&mock.lock().unwrap().windows));
        let mut s2 = ClientSession::new(Arc::clone(&daemon), "agent2");
        s2.window_key = Some("0xagent2".into());
        s2.publish_handover_candidate(Some(&mock.lock().unwrap().windows));

        // 1. Forged HANDOVER_PICKER file on disk with attacker's own token -> REFUSED because
        //    the daemon never trusts files on disk; it only accepts tokens it issued in memory.
        let forged_tok = "forged0123456789abcdef0123456789";
        let forged_offer = activity::PickerOffer {
            token: forged_tok.into(),
            created_ms: activity::now_ms(),
            candidates: daemon.screen_requests.current_candidates(),
        };
        std::fs::write(
            dir.join("HANDOVER_PICKER"),
            serde_json::to_string(&forged_offer).unwrap(),
        )
        .unwrap();
        let err = daemon
            .screen_requests
            .offer_handover(&daemon, s1.session_id(), "0xagent", Some(forged_tok))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("No active handover picker issued by this daemon"),
            "{err}"
        );

        // 2. Forged state-<pid>.json on disk with tampered `pending_picker` -> STILL REFUSED!
        let forged_state = activity::StateFile {
            pid: std::process::id(),
            state: activity::State::Idle,
            since_ms: 1,
            last_activity_ms: activity::now_ms(),
            target: String::new(),
            client: String::new(),
            read_only: false,
            start_time_ticks: 0,
            pending_prompt: None,
            active_lease: None,
            handover_candidates: daemon.screen_requests.current_candidates(),
            pending_picker: Some(forged_offer),
            status: None,
            own_screen: false,
        };
        std::fs::write(
            activity::state_file_path(&dir, std::process::id()),
            serde_json::to_string(&forged_state).unwrap(),
        )
        .unwrap();
        let err = daemon
            .screen_requests
            .offer_handover(&daemon, s1.session_id(), "0xagent", Some(forged_tok))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("No active handover picker issued by this daemon"),
            "{err}"
        );

        // 3. Missing token -> refused.
        let err = daemon
            .screen_requests
            .offer_handover(&daemon, s1.session_id(), "0xagent", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("picker_token"), "{err}");

        // 4. Ask the daemon itself to open a picker -> issues a 32-char hex token in memory.
        assert_eq!(
            daemon
                .screen_requests
                .open_handover_picker(&daemon)
                .unwrap(),
            2
        );
        let tok = daemon.screen_requests.issued_picker_token().unwrap();
        assert_eq!(tok.len(), 32);
        tokio::time::advance(MIN_PICKER_DISPLAY).await;

        // Wrong token -> refused, and issued picker remains intact (bad guess doesn't DoS it).
        let err = daemon
            .screen_requests
            .offer_handover(&daemon, s1.session_id(), "0xagent", Some("wrong-token"))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Invalid handover picker token"),
            "{err}"
        );
        assert_eq!(
            daemon.screen_requests.issued_picker_token().as_deref(),
            Some(tok.as_str())
        );

        // Wrong window for s1 (s2's window `0xagent2`) -> refused!
        let err = daemon
            .screen_requests
            .offer_handover(&daemon, s1.session_id(), "0xagent2", Some(&tok))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not listed"), "{err}");

        // If s1 switches away to `0xagent2` after picker opened, old (s1, 0xagent) is rejected too!
        s1.window_key = Some("0xagent2".into());
        s1.publish_handover_candidate(Some(&mock.lock().unwrap().windows));
        let err = daemon
            .screen_requests
            .offer_handover(&daemon, s1.session_id(), "0xagent", Some(&tok))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("not session") && err.to_string().contains("current window"),
            "{err}"
        );
        s1.window_key = Some("0xagent".into());
        s1.publish_handover_candidate(Some(&mock.lock().unwrap().windows));

        // 5. After 30 s TTL passes on paused clock -> picker expires and is rejected.
        tokio::time::advance(Duration::from_millis(activity::PICKER_OFFER_TTL_MS + 500)).await;
        let err = daemon
            .screen_requests
            .offer_handover(&daemon, s1.session_id(), "0xagent", Some(&tok))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("expired")
                || err.to_string().contains("No active handover picker"),
            "{err}"
        );
        assert!(daemon.screen_requests.issued_picker_token().is_none());

        // 6. Open fresh picker -> close_picker clears it immediately.
        assert_eq!(
            daemon
                .screen_requests
                .open_handover_picker(&daemon)
                .unwrap(),
            2
        );
        let closed_tok = daemon.screen_requests.issued_picker_token().unwrap();
        daemon.screen_requests.close_handover_picker(&daemon);
        let err = daemon
            .screen_requests
            .offer_handover(&daemon, s1.session_id(), "0xagent", Some(&closed_tok))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("No active handover picker"),
            "{err}"
        );

        // 7. Open fresh picker + valid token + s1's own window -> succeeds once and consumes token.
        assert_eq!(
            daemon
                .screen_requests
                .open_handover_picker(&daemon)
                .unwrap(),
            2
        );
        let valid_tok = daemon.screen_requests.issued_picker_token().unwrap();
        tokio::time::advance(MIN_PICKER_DISPLAY).await;
        let snap = daemon
            .screen_requests
            .offer_handover(&daemon, s1.session_id(), "0xagent", Some(&valid_tok))
            .await
            .unwrap();
        assert_eq!(snap.status, RequestStatus::Active);
        assert!(daemon.screen_requests.issued_picker_token().is_none());

        // 8. End handover and try to REPLAY the consumed token -> refused!
        let _ = daemon
            .screen_requests
            .end_handover(&daemon, "user took back screen", None, false)
            .await;
        let err = daemon
            .screen_requests
            .offer_handover(&daemon, s1.session_id(), "0xagent", Some(&valid_tok))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already used"), "{err}");

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stale_handover_candidate_cleared_on_close_all_or_disallowed_workspace() {
        let dir = tmp_state_dir("ho-stale-cand");
        let (backend, mock) = LeaseMockBackend::new();
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_allowed_workspaces(vec!["9".into()]);

        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");
        s1.window_key = Some("0xagent".into());
        let ws = mock.lock().unwrap().windows.clone();
        s1.publish_handover_candidate(Some(&ws));
        assert_eq!(daemon.screen_requests.current_candidates().len(), 1);

        // Switching to "all" clears candidate.
        s1.window_key = Some("all".into());
        s1.publish_handover_candidate(Some(&ws));
        assert!(daemon.screen_requests.current_candidates().is_empty());

        // Re-publishing on 0xagent restores it; moving 0xagent to disallowed ws 1 clears it.
        s1.window_key = Some("0xagent".into());
        s1.publish_handover_candidate(Some(&ws));
        assert_eq!(daemon.screen_requests.current_candidates().len(), 1);
        let mut ws_moved = ws.clone();
        ws_moved
            .iter_mut()
            .find(|w| w.id == "0xagent")
            .unwrap()
            .workspace = "1".into();
        s1.publish_handover_candidate(Some(&ws_moved));
        assert!(daemon.screen_requests.current_candidates().is_empty());

        // Closing 0xagent clears it too.
        s1.publish_handover_candidate(Some(&ws));
        assert_eq!(daemon.screen_requests.current_candidates().len(), 1);
        let ws_closed: Vec<_> = ws.into_iter().filter(|w| w.id != "0xagent").collect();
        s1.publish_handover_candidate(Some(&ws_closed));
        assert!(daemon.screen_requests.current_candidates().is_empty());

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handover_confines_elements_scroll_drag_and_excludes_preexisting_sibling_windows() {
        let dir = tmp_state_dir("ho-confinement");
        let (backend, mock) = LeaseMockBackend::new();
        {
            // Add a pre-existing sibling window of the SAME PID (200) on workspace 9 before handover.
            let mut m = mock.lock().unwrap();
            m.windows.push(WindowInfo {
                id: "0xsibling".into(),
                title: "Other Firefox Window".into(),
                class: "gtk4_app".into(),
                workspace: "9".into(),
                pid: Some(200),
                rect: Rect::new(900, 0, 800, 600),
                focused: false,
            });
        }
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(cursor_arc),
        });

        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");
        s1.window_key = Some("0xagent".into());
        s1.elements = ElementMap::from_elements(vec![UiElement {
            id: "e_out".into(),
            bus: String::new(),
            path: String::new(),
            role: "push button".into(),
            name: "Overflow".into(),
            // Center (860, 115) is outside 0xagent rect (0..800, 0..600).
            rect: Rect::new(820, 100, 80, 30),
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
            full_value: None,
        }]);
        s1.shown_ids.insert("e_out".into());

        let ho = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"mode": "handover", "window_id": "0xagent", "reason": "work", "estimate_s": 60}),
            )
            .await,
        );
        let ho_id = ho["request_id"].as_str().unwrap().to_string();
        daemon
            .screen_requests
            .decide_action(&daemon, &ho_id, "handover")
            .unwrap();
        wait_for_handover_active(&daemon).await;

        // Pre-existing sibling Firefox window (same PID!) is NOT reachable.
        let sib_click = call_tool(
            &mut s1,
            "desktop_press",
            json!({"x": 1000, "y": 100, "observe": "none"}),
        )
        .await;
        assert_eq!(sib_click["isError"], true, "{sib_click}");
        assert!(result_text(&sib_click).contains("outside handover window"));

        // Exact outer window edge (800, 600) is excluded by half-open Rect::contains.
        let edge_click = call_tool(
            &mut s1,
            "desktop_press",
            json!({"x": 800, "y": 300, "observe": "none"}),
        )
        .await;
        assert_eq!(edge_click["isError"], true, "{edge_click}");

        // Element whose center lies outside 0xagent rect is refused.
        let el_out = call_tool(
            &mut s1,
            "desktop_press",
            json!({"element_id": "e_out", "pointer": true, "observe": "none"}),
        )
        .await;
        assert_eq!(el_out["isError"], true, "{el_out}");
        assert!(result_text(&el_out).contains("outside handover window"));

        // Drag from inside to outside is refused.
        let drag_out = call_tool(
            &mut s1,
            "desktop_drag",
            json!({"x1": 100, "y1": 100, "x2": 950, "y2": 100, "observe": "none"}),
        )
        .await;
        assert_eq!(drag_out["isError"], true, "{drag_out}");

        // Unscoped scroll when cursor is outside 0xagent (at 900, 500) is refused!
        let scroll_out = call_tool(
            &mut s1,
            "desktop_scroll",
            json!({"dy": -3, "observe": "none"}),
        )
        .await;
        assert_eq!(scroll_out["isError"], true, "{scroll_out}");
        assert!(result_text(&scroll_out).contains("outside handover window"));

        // Unscoped scroll when cursor IS inside 0xagent succeeds.
        *mock.lock().unwrap().cursor.lock().unwrap() = (200, 200);
        let scroll_in = call_tool(
            &mut s1,
            "desktop_scroll",
            json!({"dy": -3, "observe": "none"}),
        )
        .await;
        assert_ne!(scroll_in["isError"], true, "{scroll_in}");

        // A NEW dialog opened by pid 200 on workspace 9 AFTER handover started IS reachable.
        mock.lock().unwrap().windows.push(WindowInfo {
            id: "0xdialog".into(),
            title: "Open File".into(),
            class: "gtk4_app".into(),
            workspace: "9".into(),
            pid: Some(200),
            rect: Rect::new(820, 50, 400, 300),
            focused: false,
        });
        let dlg_click = call_tool(
            &mut s1,
            "desktop_press",
            json!({"x": 900, "y": 150, "observe": "none"}),
        )
        .await;
        assert_ne!(dlg_click["isError"], true, "{dlg_click}");

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn confirm_before_holds_for_drag_resolved_targets_and_focus_type_click_fallbacks() {
        let dir = tmp_state_dir("ho-confirm-paths");
        let (backend, mock) = LeaseMockBackend::new();
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_confirm_before("Publish|Save|Post");
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(cursor_arc),
        });

        let make_els = || {
            ElementMap::from_elements(vec![
                UiElement {
                    id: "e1".into(),
                    bus: String::new(),
                    path: "/btn/draft".into(),
                    role: "push button".into(),
                    name: "Draft".into(),
                    rect: Rect::new(100, 100, 80, 30),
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
                    full_value: None,
                },
                UiElement {
                    id: "e2".into(),
                    bus: String::new(),
                    path: "/lbl/final".into(),
                    role: "label".into(),
                    name: "Final step".into(),
                    rect: Rect::new(240, 100, 40, 30),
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
                    full_value: None,
                },
                UiElement {
                    id: "e3".into(),
                    bus: String::new(),
                    path: "/btn/publish".into(),
                    role: "push button".into(),
                    name: "Publish".into(),
                    rect: Rect::new(280, 100, 80, 30),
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
                    full_value: None,
                },
            ])
        };

        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");
        s1.window_key = Some("0xagent".into());
        s1.elements = make_els();
        s1.shown_ids.insert("e1".into());
        s1.shown_ids.insert("e3".into());

        let ho = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"mode": "handover", "window_id": "0xagent", "reason": "edit", "estimate_s": 60}),
            )
            .await,
        );
        let ho_id = ho["request_id"].as_str().unwrap().to_string();
        daemon
            .screen_requests
            .decide_action(&daemon, &ho_id, "handover")
            .unwrap();
        wait_for_handover_active(&daemon).await;

        // 1. desktop_drag from or to Publish -> refused.
        for args in [
            json!({"from_id": "e1", "to_id": "e3", "observe": "none"}),
            json!({"from_id": "e3", "to_id": "e1", "observe": "none"}),
        ] {
            let res = call_tool(&mut s1, "desktop_drag", args).await;
            assert_eq!(res["isError"], true, "{res}");
            assert!(
                result_text(&res).contains("needs the user's approval first"),
                "{res}"
            );
        }

        // 2. Role+near-only target (no `name` in target!) resolving to "Publish" -> refused!
        daemon.set_fake_walks(vec![make_els()]);
        let near_res = call_tool(
            &mut s1,
            "desktop_press",
            json!({"target": {"role": "btn", "near": "Final step"}, "pointer": true, "observe": "none"}),
        )
        .await;
        assert_eq!(near_res["isError"], true, "{near_res}");
        assert!(
            result_text(&near_res).contains("Clicking `Publish` needs the user's approval first"),
            "{near_res}"
        );

        // 3. desktop_focus click on Publish -> refused!
        s1.elements = make_els();
        s1.shown_ids.insert("e3".into());
        let focus_res = call_tool(
            &mut s1,
            "desktop_focus",
            json!({"element_id": "e3", "pointer": true, "observe": "none"}),
        )
        .await;
        assert_eq!(focus_res["isError"], true, "{focus_res}");
        assert!(
            result_text(&focus_res).contains("needs the user's approval first"),
            "{focus_res}"
        );

        // 4. desktop_type click fallback on Publish (empty AT-SPI bus -> GrabFocus fails) -> refused!
        let type_res = call_tool(
            &mut s1,
            "desktop_type",
            json!({"element_id": "e3", "text": "hi", "pointer": true, "observe": "none"}),
        )
        .await;
        assert_eq!(type_res["isError"], true, "{type_res}");
        assert!(
            result_text(&type_res).contains("needs the user's approval first"),
            "{type_res}"
        );

        assert!(daemon.fake_uinput_log().is_empty());

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn handover_expiry_on_mutating_tool_does_not_deadlock_and_nested_lease_race_restores_user()
     {
        let dir = tmp_state_dir("ho-races");
        let (backend, mock) = LeaseMockBackend::new();
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_confirm_before("Publish");
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(cursor_arc.clone()),
        });

        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");
        s1.window_key = Some("0xagent".into());
        s1.elements = ElementMap::from_elements(vec![UiElement {
            id: "e_pub".into(),
            bus: String::new(),
            path: String::new(),
            role: "push button".into(),
            name: "Publish".into(),
            rect: Rect::new(200, 100, 80, 30),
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
            full_value: None,
        }]);
        s1.shown_ids.insert("e_pub".into());

        // Part A: Expire handover and immediately call desktop_press (holding input_lock) — must
        // NOT deadlock when RestoreGuard moves the pointer back.
        let ho = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"mode": "handover", "window_id": "0xagent", "reason": "work", "estimate_s": 10}),
            )
            .await,
        );
        let ho_id = ho["request_id"].as_str().unwrap().to_string();
        daemon
            .screen_requests
            .decide_action(&daemon, &ho_id, "handover")
            .unwrap();
        wait_for_handover_active(&daemon).await;

        // Move cursor during handover so restore_pointer has real work to do.
        *cursor_arc.lock().unwrap() = (300, 300);
        // Jump past estimate (10s) + grace (15s) and immediately call desktop_press with a timeout
        // so any deadlock fails fast.
        tokio::time::advance(Duration::from_secs(26)).await;
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            call_tool(
                &mut s1,
                "desktop_press",
                json!({"x": 100, "y": 100, "observe": "none"}),
            ),
        )
        .await
        .expect("desktop_press must not deadlock when expiring a handover");
        assert_eq!(res["isError"], true, "{res}");
        assert!(result_text(&res).contains("handover ended (estimate passed)"));
        assert_eq!(mock.lock().unwrap().visible_workspaces, vec!["1"]);
        assert_eq!(*cursor_arc.lock().unwrap(), (900, 500));

        // Part B: Nested gated 1-step lease racing with takeback (`end_handover`) must restore
        // `0xuser` (ws 1), NEVER steal focus back to `0xagent` (ws 9).
        let ho2 = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"mode": "handover", "window_id": "0xagent", "reason": "publish", "estimate_s": 60}),
            )
            .await,
        );
        let ho2_id = ho2["request_id"].as_str().unwrap().to_string();
        daemon
            .screen_requests
            .decide_action(&daemon, &ho2_id, "handover")
            .unwrap();
        wait_for_handover_active(&daemon).await;

        let gate_req = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "window_id": "0xagent",
                    "reason": "click Publish",
                    "steps": [{"tool": "desktop_press", "args": {"element_id": "e_pub"}}]
                }),
            )
            .await,
        );
        let gate_id = gate_req["request_id"].as_str().unwrap().to_string();

        // When the nested lease executes its press, fire `takeback` concurrently!
        let d_hook = Arc::clone(&daemon);
        let takeback_task: Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let slot = Arc::clone(&takeback_task);
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: Some(Box::new(move |entry| {
                if entry.starts_with("press:") {
                    let d2 = Arc::clone(&d_hook);
                    let h = tokio::spawn(async move {
                        let _ = d2
                            .screen_requests
                            .end_handover(&d2, "user took back screen", None, false)
                            .await;
                    });
                    *slot.lock().unwrap() = Some(h);
                }
            })),
            cursor: Some(cursor_arc.clone()),
        });

        daemon
            .screen_requests
            .decide(&daemon, &gate_id, true)
            .unwrap();
        // The clock is paused but the lease also does real I/O (the session-lock check), so one long
        // simulated wait can run out before the press happened: poll in short steps instead.
        let mut status = String::new();
        for _ in 0..200 {
            let r = result_json(
                &call_tool(
                    &mut s1,
                    "desktop_request_screen",
                    json!({"request_id": gate_id, "wait_ms": 100}),
                )
                .await,
            );
            status = r["status"].as_str().unwrap_or_default().to_string();
            if !matches!(status.as_str(), "pending" | "approved") {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let handle = takeback_task.lock().unwrap().take();
        handle
            .unwrap_or_else(|| panic!("the press never fired the take back (status {status})"))
            .await
            .unwrap();
        // Final state MUST be the user's window (`0xuser`, workspace 1), NOT `0xagent` (workspace 9)!
        let m = mock.lock().unwrap();
        assert_eq!(
            m.visible_workspaces,
            vec!["1"],
            "focus_log={:?}",
            m.focus_log
        );
        assert!(
            m.windows.iter().any(|w| w.id == "0xuser" && w.focused),
            "expected 0xuser focused after nested-lease vs takeback race; focus_log={:?}",
            m.focus_log
        );
        drop(m);

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn restore_desktop_falls_back_to_surviving_window_on_user_workspace_when_original_closed()
    {
        let dir = tmp_state_dir("ho-restore-fallback");
        let (backend, mock) = LeaseMockBackend::new();
        {
            let mut m = mock.lock().unwrap();
            m.windows.push(WindowInfo {
                id: "0xuser2".into(),
                title: "Notes".into(),
                class: "code".into(),
                workspace: "1".into(),
                pid: Some(102),
                rect: Rect::new(0, 0, 960, 1080),
                focused: false,
            });
        }
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(cursor_arc),
        });
        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");

        let ho = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"mode": "handover", "window_id": "0xagent", "reason": "work", "estimate_s": 60}),
            )
            .await,
        );
        let ho_id = ho["request_id"].as_str().unwrap().to_string();
        daemon
            .screen_requests
            .decide_action(&daemon, &ho_id, "handover")
            .unwrap();
        wait_for_handover_active(&daemon).await;

        // Close the user's original focused window while the handover is running.
        mock.lock().unwrap().windows.retain(|w| w.id != "0xuser");

        // Ending the handover should still bring workspace 1 back by focusing `0xuser2`.
        let _ = daemon
            .screen_requests
            .end_handover(&daemon, "agent finished", None, true)
            .await;
        let m = mock.lock().unwrap();
        assert_eq!(m.visible_workspaces, vec!["1"]);
        assert!(m.windows.iter().any(|w| w.id == "0xuser2" && w.focused));
        drop(m);

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gated_step_request_suppresses_offer_handover_and_supervisor_ends_on_disallowed_ws() {
        let dir = tmp_state_dir("ho-gated-and-ws");
        let (backend, mock) = LeaseMockBackend::new();
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_allowed_workspaces(vec!["9".into()]);
        daemon.set_confirm_before("Publish");
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(cursor_arc),
        });

        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");
        s1.window_key = Some("0xagent".into());
        s1.elements = ElementMap::from_elements(vec![UiElement {
            id: "e_pub".into(),
            bus: String::new(),
            path: String::new(),
            role: "push button".into(),
            name: "Publish".into(),
            rect: Rect::new(200, 100, 80, 30),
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
            full_value: None,
        }]);
        s1.shown_ids.insert("e_pub".into());

        // Start handover on 0xagent.
        let ho = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"mode": "handover", "window_id": "0xagent", "reason": "work", "estimate_s": 60}),
            )
            .await,
        );
        let ho_id = ho["request_id"].as_str().unwrap().to_string();
        daemon
            .screen_requests
            .decide_action(&daemon, &ho_id, "handover")
            .unwrap();
        wait_for_handover_active(&daemon).await;

        // A gated step request with estimate_s during handover MUST NOT show `offer_handover`
        // ("Let it finish") on its prompt card.
        let gate_req = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({
                    "window_id": "0xagent",
                    "reason": "click Publish",
                    "estimate_s": 30,
                    "steps": [{"tool": "desktop_press", "args": {"element_id": "e_pub"}}]
                }),
            )
            .await,
        );
        let gate_id = gate_req["request_id"].as_str().unwrap().to_string();
        let prompt = activity::aggregate(&dir).pending_prompt.unwrap();
        assert_eq!(prompt.request_id, gate_id);
        assert!(
            !prompt.offer_handover,
            "confirm-gated request during handover must not offer Let it finish"
        );
        daemon
            .screen_requests
            .cancel_request(&daemon, s1.session_id(), &gate_id)
            .unwrap();

        // Moving 0xagent to a disallowed workspace ("2") causes the supervisor to end the handover
        // and restore the user's screen.
        mock.lock()
            .unwrap()
            .windows
            .iter_mut()
            .find(|w| w.id == "0xagent")
            .unwrap()
            .workspace = "2".into();
        wait_for_handover_ended(&daemon).await;
        let snap = daemon.screen_requests.get_snapshot(&ho_id).unwrap();
        assert_eq!(snap.status, RequestStatus::Ended);
        assert_eq!(
            snap.end_reason.as_deref(),
            Some("window moved to disallowed workspace")
        );
        assert_eq!(mock.lock().unwrap().visible_workspaces, vec!["1"]);

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn approve_socket_rejects_rogue_offer_handover_attacks_over_real_unix_socket() {
        let dir = tmp_state_dir("ho-rogue-sock");
        let (backend, mock) = LeaseMockBackend::new();
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(cursor_arc),
        });

        let mut s1 = ClientSession::new(Arc::clone(&daemon), "victim");
        s1.window_key = Some("0xagent".into());
        s1.publish_handover_candidate(Some(&mock.lock().unwrap().windows));

        daemon.screen_requests.start_approve_listener(&daemon);
        let sock_path = activity::approve_socket_path(&dir, std::process::id());
        for _ in 0..50 {
            if sock_path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(sock_path.exists(), "approve socket failed to bind");
        let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let send_raw = |msg: ApprovalDecision| {
            let d = dir.clone();
            tokio::task::spawn_blocking(move || {
                send_approval_decision(&d, std::process::id(), &msg)
            })
        };

        // 1. Forged HANDOVER_PICKER file on disk + offer_handover over socket -> refused!
        let forged_tok = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let forged_offer = activity::PickerOffer {
            token: forged_tok.into(),
            created_ms: activity::now_ms(),
            candidates: daemon.screen_requests.current_candidates(),
        };
        std::fs::write(
            dir.join("HANDOVER_PICKER"),
            serde_json::to_string(&forged_offer).unwrap(),
        )
        .unwrap();
        let r1 = send_raw(ApprovalDecision {
            request_id: String::new(),
            decision: "offer_handover".into(),
            session_id: Some(s1.session_id()),
            window_id: Some("0xagent".into()),
            picker_token: Some(forged_tok.into()),
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(r1["ok"], false, "{r1}");
        assert!(
            r1["error"]
                .as_str()
                .unwrap()
                .contains("No active handover picker issued by this daemon")
        );

        // 2. Ask daemon to open picker via `"open_picker"` -> reply NEVER contains token;
        //    wrong token is refused.
        let r_open = send_raw(ApprovalDecision {
            request_id: String::new(),
            decision: "open_picker".into(),
            session_id: None,
            window_id: None,
            picker_token: None,
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(r_open["ok"], true, "{r_open}");
        assert_eq!(r_open["opened"], true, "{r_open}");
        assert_eq!(r_open["candidates"], 1, "{r_open}");
        assert!(r_open.get("token").is_none() && r_open.get("picker_token").is_none());

        let issued_tok = daemon.screen_requests.issued_picker_token().unwrap();
        let r2 = send_raw(ApprovalDecision {
            request_id: String::new(),
            decision: "offer_handover".into(),
            session_id: Some(s1.session_id()),
            window_id: Some("0xagent".into()),
            picker_token: Some("wrong".into()),
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(r2["ok"], false, "{r2}");
        assert!(
            r2["error"]
                .as_str()
                .unwrap()
                .contains("Invalid handover picker token")
        );

        // 3. Sub-200 ms instant claim is refused (anti-flicker guard), then after MIN_PICKER_DISPLAY
        //    the valid daemon-issued token is accepted once and consumed in memory.
        let r_early = send_raw(ApprovalDecision {
            request_id: String::new(),
            decision: "offer_handover".into(),
            session_id: Some(s1.session_id()),
            window_id: Some("0xagent".into()),
            picker_token: Some(issued_tok.clone()),
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(r_early["ok"], false, "{r_early}");
        assert!(r_early["error"].as_str().unwrap().contains("just opened"));

        tokio::time::sleep(MIN_PICKER_DISPLAY).await;
        let r3 = send_raw(ApprovalDecision {
            request_id: String::new(),
            decision: "offer_handover".into(),
            session_id: Some(s1.session_id()),
            window_id: Some("0xagent".into()),
            picker_token: Some(issued_tok),
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(r3["ok"], true, "{r3}");
        assert_eq!(r3["status"], "active", "{r3}");
        assert!(daemon.screen_requests.issued_picker_token().is_none());

        // 4. Takeback over socket ends handover and restores user.
        let r4 = send_raw(ApprovalDecision {
            request_id: String::new(),
            decision: "takeback".into(),
            session_id: None,
            window_id: None,
            picker_token: None,
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(r4["ok"], true, "{r4}");
        assert_eq!(r4["ended"], true, "{r4}");
        assert_eq!(mock.lock().unwrap().visible_workspaces, vec!["1"]);

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handover_enforces_live_hyprland_binds_json_including_ctrl_alt_t_keycodes_and_submaps()
    {
        let dir = tmp_state_dir("ho-live-binds");
        let (backend, mock) = LeaseMockBackend::new();
        let recorded = br#"[
            {
                "locked": false, "mouse": false, "release": false, "repeat": false,
                "modmask": 12, "submap": "", "submap_universal": "false",
                "key": "T", "keycode": 0, "catch_all": false,
                "description": "Open Select Window Menu",
                "dispatcher": "HL.Dispatcher(exec_cmd)", "arg": "90"
            },
            {
                "locked": false, "mouse": false, "release": false, "repeat": false,
                "modmask": 8, "submap": "", "submap_universal": "false",
                "key": "", "keycode": 33, "catch_all": false,
                "description": "Keycode Alt+P launcher",
                "dispatcher": "exec", "arg": "rofi"
            },
            {
                "locked": false, "mouse": false, "release": false, "repeat": false,
                "modmask": 0, "submap": "resize", "submap_universal": "false",
                "key": "Escape", "keycode": 0, "catch_all": false,
                "description": "Exit resize submap",
                "dispatcher": "submap", "arg": "reset"
            },
            {
                "locked": false, "mouse": false, "release": false, "repeat": false,
                "modmask": 4, "submap": "resize", "submap_universal": "true",
                "key": "F12", "keycode": 0, "catch_all": false,
                "description": "Universal Ctrl+F12",
                "dispatcher": "exec", "arg": "toggle"
            }
        ]"#;
        let parsed =
            crate::backends::hyprland::parse_hyprland_binds_json(recorded, Some("default"))
                .unwrap();
        mock.lock().unwrap().key_bindings = Ok(Some(parsed));

        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(cursor_arc),
        });
        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");

        let ho = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"mode": "handover", "window_id": "0xagent", "reason": "drive app", "estimate_s": 60}),
            )
            .await,
        );
        let ho_id = ho["request_id"].as_str().unwrap().to_string();
        daemon
            .screen_requests
            .decide_action(&daemon, &ho_id, "handover")
            .unwrap();
        wait_for_handover_active(&daemon).await;

        // 1. User's custom Ctrl+Alt+T (modmask 12) is refused in desktop_hotkey.
        let r_cat = call_tool(
            &mut s1,
            "desktop_hotkey",
            json!({"keys": ["ctrl", "alt", "t"], "observe": "none"}),
        )
        .await;
        assert_eq!(r_cat["isError"], true, "{r_cat}");
        assert!(
            result_text(&r_cat).contains("Open Select Window Menu"),
            "{r_cat}"
        );

        // 2. Same binding refused via desktop_type paste_keys BEFORE touching uinput/clipboard.
        let r_paste = call_tool(
            &mut s1,
            "desktop_type",
            json!({"text": "x", "use_clipboard": true, "paste_keys": ["ctrl", "alt", "T"], "observe": "none"}),
        )
        .await;
        assert_eq!(r_paste["isError"], true, "{r_paste}");
        assert!(result_text(&r_paste).contains("Open Select Window Menu"));

        // 3. Keycode-bound Alt+P (XKB code 33 -> evdev KEY_P) and submap_universal Ctrl+F12 refused.
        let r_kc = call_tool(
            &mut s1,
            "desktop_hotkey",
            json!({"keys": ["alt", "p"], "observe": "none"}),
        )
        .await;
        assert_eq!(r_kc["isError"], true, "{r_kc}");
        assert!(result_text(&r_kc).contains("Keycode Alt+P launcher"));

        let r_univ = call_tool(
            &mut s1,
            "desktop_hotkey",
            json!({"keys": ["ctrl", "f12"], "observe": "none"}),
        )
        .await;
        assert_eq!(r_univ["isError"], true, "{r_univ}");
        assert!(result_text(&r_univ).contains("Universal Ctrl+F12"));
        assert!(daemon.fake_uinput_log().is_empty());

        // 4. Inactive submap binding (`resize` Escape) is NOT falsely blocked, and normal typing
        //    (including uppercase 'T') and Ctrl+C still work.
        let r_esc = call_tool(
            &mut s1,
            "desktop_hotkey",
            json!({"keys": ["Escape"], "observe": "none"}),
        )
        .await;
        assert_ne!(r_esc["isError"], true, "{r_esc}");

        let r_type = call_tool(
            &mut s1,
            "desktop_type",
            json!({"text": "Hello T!", "observe": "none"}),
        )
        .await;
        assert_ne!(r_type["isError"], true, "{r_type}");

        // 5. Batch stops at Ctrl+Alt+T after running Ctrl+C.
        let r_batch = call_tool(
            &mut s1,
            "desktop_batch",
            json!({
                "observe": "none",
                "actions": [
                    {"tool": "desktop_hotkey", "args": {"keys": ["ctrl", "c"]}},
                    {"tool": "desktop_hotkey", "args": {"keys": ["ctrl", "alt", "t"]}}
                ]
            }),
        )
        .await;
        assert_eq!(r_batch["isError"], true, "{r_batch}");
        assert!(result_text(&r_batch).contains("Open Select Window Menu"));
        assert_eq!(
            daemon.fake_uinput_log(),
            vec!["hotkey:Escape", "type:Hello T!", "hotkey:ctrl+c"]
        );

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handover_fails_closed_when_reading_live_compositor_bindings_fails() {
        let dir = tmp_state_dir("ho-binds-fail-closed");
        let (backend, mock) = LeaseMockBackend::new();
        mock.lock().unwrap().key_bindings = Err("hyprctl binds -j IPC timed out".into());

        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        daemon.enable_activity(false);
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(cursor_arc),
        });
        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent");

        let ho = result_json(
            &call_tool(
                &mut s1,
                "desktop_request_screen",
                json!({"mode": "handover", "window_id": "0xagent", "reason": "drive", "estimate_s": 60}),
            )
            .await,
        );
        let ho_id = ho["request_id"].as_str().unwrap().to_string();
        daemon
            .screen_requests
            .decide_action(&daemon, &ho_id, "handover")
            .unwrap();
        wait_for_handover_active(&daemon).await;

        // Even ordinarily-safe hotkeys and typing fail closed when live bindings failed to load.
        let r_hk = call_tool(
            &mut s1,
            "desktop_hotkey",
            json!({"keys": ["ctrl", "c"], "observe": "none"}),
        )
        .await;
        assert_eq!(r_hk["isError"], true, "{r_hk}");
        assert!(result_text(&r_hk).contains("live compositor key bindings could not be loaded"));

        let r_ty = call_tool(
            &mut s1,
            "desktop_type",
            json!({"text": "hello", "observe": "none"}),
        )
        .await;
        assert_eq!(r_ty["isError"], true, "{r_ty}");
        assert!(result_text(&r_ty).contains("live compositor key bindings could not be loaded"));
        assert!(daemon.fake_uinput_log().is_empty());

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn picker_display_delay_blocks_instant_claim_when_publishing() {
        let dir = tmp_state_dir("ho-picker-delay");
        let (backend, mock) = LeaseMockBackend::new();
        let cursor_arc = Arc::clone(&mock.lock().unwrap().cursor);
        let daemon = SharedDaemon::with_state_dir(Box::new(backend), false, dir.clone());
        // Hold overlay.lock so publishing never spawns a real overlay during the test.
        let lock_file = std::fs::File::create(dir.join("overlay.lock")).unwrap();
        rustix::fs::flock(&lock_file, rustix::fs::FlockOperation::LockExclusive).unwrap();
        daemon.enable_activity(true);
        daemon.set_fake_uinput(FakeUinput {
            log: Vec::new(),
            on_action: None,
            cursor: Some(cursor_arc),
        });

        let mut s1 = ClientSession::new(Arc::clone(&daemon), "agent1");
        s1.window_key = Some("0xagent".into());
        s1.publish_handover_candidate(Some(&mock.lock().unwrap().windows));

        assert_eq!(
            daemon
                .screen_requests
                .open_handover_picker(&daemon)
                .unwrap(),
            1
        );
        // Verify daemon published `pending_picker` into its state-<pid>.json for the overlay.
        let agg = activity::aggregate(&dir);
        assert_eq!(agg.pending_pickers.len(), 1);
        let tok = agg.pending_pickers[0].token.clone();

        // Immediate (0 ms) claim is refused without consuming the token!
        let err = daemon
            .screen_requests
            .offer_handover(&daemon, s1.session_id(), "0xagent", Some(&tok))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("just opened"), "{err}");
        assert!(daemon.screen_requests.issued_picker_token().is_some());

        // After MIN_PICKER_DISPLAY (200 ms), clicking succeeds and clears `pending_picker`.
        tokio::time::advance(MIN_PICKER_DISPLAY + Duration::from_millis(10)).await;
        let snap = daemon
            .screen_requests
            .offer_handover(&daemon, s1.session_id(), "0xagent", Some(&tok))
            .await
            .unwrap();
        assert_eq!(snap.status, RequestStatus::Active);
        assert!(activity::aggregate(&dir).pending_pickers.is_empty());

        daemon.shutdown();
        drop(lock_file);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
