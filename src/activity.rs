//! Cross-process "agent activity" state: which server processes are observing or
//! controlling the screen, plus the panic-stop (`STOP`) file.
//!
//! Every server process owns `state-<pid>.json` in the state directory. Readers (the
//! border overlay, `status`, `doctor`) aggregate all live files. A `STOP` file in the same
//! directory blocks every mutating tool in every process.

use std::fs::OpenOptions;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Notify;

/// How long the state stays elevated after the last activity before dropping to idle.
pub const LINGER: Duration = Duration::from_secs(2);
const MIN_OVERLAY_RESPAWN: Duration = Duration::from_secs(10);
const PERSIST_REFRESH: Duration = Duration::from_millis(500);
const STALE_TMP_AGE: Duration = Duration::from_secs(30);

pub const STOP_MESSAGE: &str =
    "Input blocked: panic stop is active (run `linux-desktop-mcp resume`)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Idle,
    /// Working where the user is not: background (AT-SPI only) input, or a window on a hidden
    /// workspace. The user's keyboard and mouse are untouched: the overlay shows a corner badge,
    /// not a border. Ranked below the border states, which win while they are active.
    Background,
    Observing,
    Controlling,
    /// A screen request is waiting for the user to click Allow or Deny.
    Asking,
    /// An approved screen lease is actively running on the user's screen.
    Lease,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Background => "background",
            State::Observing => "observing",
            State::Controlling => "controlling",
            State::Asking => "asking",
            State::Lease => "lease",
        }
    }
}

/// Kind of interactive screen-access prompt shown by the overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptKind {
    #[default]
    Steps,
    Handover,
}

/// Metadata for a pending screen request published in `state-<pid>.json` so the overlay
/// (and notification fallback) can display the Allow/Deny (or Hand over/Let it finish) prompt
/// and optional deadline bar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPrompt {
    pub request_id: String,
    pub reason: String,
    pub window_label: String,
    #[serde(default)]
    pub steps: Vec<String>,
    /// Wall-clock milliseconds (UNIX epoch) when the request was created.
    pub created_ms: u64,
    /// Optional wall-clock milliseconds (UNIX epoch) when the request auto-expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    /// Daemon PID owning this request (routes approval over `approve-<pid>.sock`).
    pub daemon_pid: u32,
    /// `steps` (default) or `handover` (`mode: "handover"` request).
    #[serde(default)]
    pub kind: PromptKind,
    /// Agent-stated estimate in seconds (always set for `Handover`; optional for `Steps`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate_s: Option<u64>,
    /// For `Steps` requests: when true, show a third **Let it finish** button (set when
    /// `estimate_s` was supplied or after 2 approved step requests within 5 minutes for the same
    /// window).
    #[serde(default)]
    pub offer_handover: bool,
}

/// Metadata for an active screen lease or handover published in `state-<pid>.json` so the overlay
/// can show the solid orange border plus countdown or handover estimate badge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveLease {
    pub request_id: String,
    pub window_label: String,
    /// Wall-clock milliseconds (UNIX epoch) when the lease cap or current handover estimate expires.
    pub ends_at_ms: u64,
    /// True when this is an interactive handover rather than a bounded step lease.
    #[serde(default)]
    pub handover: bool,
    /// Daemon PID owning this lease/handover (routes Take back clicks over `approve-<pid>.sock`).
    #[serde(default)]
    pub daemon_pid: u32,
    /// Wall-clock ms when the agent last set/updated `estimate_s` (`None` while awaiting initial
    /// estimate on a user-offered handover).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate_updated_ms: Option<u64>,
    /// Wall-clock ms when the handover hard-ends (estimate + 15 s grace, or 20 s initial window).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hard_ends_at_ms: Option<u64>,
    /// True while a user-offered handover is waiting for the agent's first `estimate_s`.
    #[serde(default)]
    pub awaiting_estimate: bool,
}

/// A connected agent session with a session window that the user can pick in the
/// `linux-desktop-mcp handover` overlay card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoverCandidate {
    pub daemon_pid: u32,
    pub session_id: u64,
    pub client: String,
    pub window_id: String,
    pub window_label: String,
    #[serde(default)]
    pub last_action: String,
}

/// What the user should know about the agent's current task, kept on screen *between* tool calls
/// (an agent spends most of its time thinking, when no call is running).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgentStatus {
    /// The agent's own short words (`note` on any tool, or `desktop_status`). May be empty.
    #[serde(default)]
    pub note: String,
    /// The last action in plain words; never contains typed text.
    #[serde(default)]
    pub action: String,
    /// The last action was on something the user cannot see.
    #[serde(default)]
    pub background: bool,
    /// The agent said the task is finished.
    #[serde(default)]
    pub done: bool,
    /// So far the agent has only looked at a visible window: nothing pressed, typed or focused.
    #[serde(default)]
    pub looked_only: bool,
    /// Wall-clock ms of the last change to `note` or `done`.
    #[serde(default)]
    pub updated_ms: u64,
}

/// An [`AgentStatus`] with the process it came from and how recently that process was active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveStatus {
    pub pid: u32,
    pub last_activity_ms: u64,
    pub status: AgentStatus,
}

/// Longest status note shown on screen, in characters.
pub const MAX_NOTE_CHARS: usize = 80;
/// A look at the screen counts as part of a task only when another came this recently, so one
/// stray snapshot does not leave a "thinking" status behind.
const TASK_LOOK_WINDOW: Duration = Duration::from_secs(60);

/// Single-line, bounded version of an agent-supplied note (it is drawn on the user's screen).
pub fn sanitize_note(raw: &str) -> String {
    let flat: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        // Bidi overrides could reorder the rest of the line.
        .filter(|c| !matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200B}'..='\u{200F}'))
        .collect();
    let words = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if words.chars().count() <= MAX_NOTE_CHARS {
        return words;
    }
    let mut cut: String = words.chars().take(MAX_NOTE_CHARS - 1).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('…');
    cut
}

/// Contents of `state-<pid>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateFile {
    pub pid: u32,
    pub state: State,
    pub since_ms: u64,
    pub last_activity_ms: u64,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub client: String,
    #[serde(default)]
    pub read_only: bool,
    /// Process start time in clock ticks since boot (`/proc/<pid>/stat` field 22),
    /// used to defeat PID reuse when checking liveness. `0` means unspecified (legacy files).
    #[serde(default)]
    pub start_time_ticks: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_prompt: Option<PendingPrompt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_lease: Option<ActiveLease>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handover_candidates: Vec<HandoverCandidate>,
    /// Daemon-issued session-picker offer published while `linux-desktop-mcp handover` is showing
    /// the picker card. The daemon itself is the sole source of truth for its token in memory;
    /// this field only conveys the offer to the overlay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_picker: Option<PickerOffer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<AgentStatus>,
    /// The agent works on a virtual screen of its own, not on the user's.
    #[serde(default)]
    pub own_screen: bool,
}

/// Combined view over all live server processes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Aggregate {
    pub state: State,
    pub target: String,
    pub client: String,
    pub stopped: bool,
    /// Number of live server processes that have a state file.
    pub live: usize,
    /// Pending screen request to display in the overlay prompt, if any.
    pub pending_prompt: Option<PendingPrompt>,
    /// Active screen lease or handover for badge display, if any.
    pub active_lease: Option<ActiveLease>,
    /// Connected sessions with a window across all live daemons (for the handover picker card).
    pub handover_candidates: Vec<HandoverCandidate>,
    /// Active daemon-issued picker offers across all live daemons (for the overlay picker card).
    pub pending_pickers: Vec<PickerOffer>,
    /// Task status to show: the busiest process's own, else the most recently active one's.
    pub status: Option<LiveStatus>,
    /// The process shown works on its own virtual screen.
    pub own_screen: bool,
}

impl Aggregate {
    pub fn idle() -> Self {
        Self {
            state: State::Idle,
            target: String::new(),
            client: String::new(),
            stopped: false,
            live: 0,
            pending_prompt: None,
            active_lease: None,
            handover_candidates: Vec::new(),
            pending_pickers: Vec::new(),
            status: None,
            own_screen: false,
        }
    }
}

fn effective_file_state(f: &StateFile) -> State {
    let mut s = f.state;
    if f.pending_prompt.is_some() {
        s = s.max(State::Asking);
    }
    if f.active_lease.is_some() {
        s = s.max(State::Lease);
    }
    s
}

fn aggregate_files_by(
    files: &[StateFile],
    stopped: bool,
    alive: impl Fn(&StateFile) -> bool,
) -> Aggregate {
    let mut agg = Aggregate {
        stopped,
        ..Aggregate::idle()
    };
    let mut best: Option<(State, &StateFile)> = None;
    let mut best_prompt: Option<&PendingPrompt> = None;
    let mut best_lease: Option<(u64, &ActiveLease)> = None;
    let mut latest_status: Option<&StateFile> = None;
    for f in files.iter().filter(|f| alive(f)) {
        agg.live += 1;
        let eff = effective_file_state(f);
        let better = match best {
            None => true,
            Some((bs, b)) => (eff, f.last_activity_ms) > (bs, b.last_activity_ms),
        };
        if better {
            best = Some((eff, f));
        }
        if f.status.is_some()
            && latest_status.is_none_or(|cur| f.last_activity_ms > cur.last_activity_ms)
        {
            latest_status = Some(f);
        }
        if let Some(p) = &f.pending_prompt
            && best_prompt.is_none_or(|cur| p.created_ms < cur.created_ms)
        {
            best_prompt = Some(p);
        }
        if let Some(l) = &f.active_lease
            && best_lease.is_none_or(|(ts, _)| f.last_activity_ms > ts)
        {
            best_lease = Some((f.last_activity_ms, l));
        }
        agg.handover_candidates
            .extend(f.handover_candidates.iter().cloned());
        if let Some(pk) = &f.pending_picker
            && !pk.token.is_empty()
            && !pk.candidates.is_empty()
        {
            agg.pending_pickers.push(pk.clone());
        }
    }
    agg.handover_candidates
        .sort_by_key(|c| (c.daemon_pid, c.session_id));
    agg.pending_pickers.sort_by_key(|p| {
        (
            p.created_ms,
            p.candidates.first().map_or(0, |c| c.daemon_pid),
        )
    });
    if let Some((eff, b)) = best {
        agg.state = eff;
        if eff != State::Idle {
            agg.target = b.target.clone();
            agg.client = b.client.clone();
            latest_status = Some(b);
        }
    }
    agg.own_screen = latest_status
        .or(best.map(|(_, f)| f))
        .is_some_and(|f| f.own_screen);
    agg.status = latest_status.and_then(|f| {
        f.status.as_ref().map(|s| LiveStatus {
            pid: f.pid,
            last_activity_ms: f.last_activity_ms,
            status: s.clone(),
        })
    });
    agg.pending_prompt = best_prompt.cloned();
    agg.active_lease = best_lease.map(|(_, l)| l.clone());
    agg
}

/// Pure aggregation: controlling beats observing beats idle; among processes in the winning
/// state the most recently active one supplies the target. Dead processes are ignored.
pub fn aggregate_files(
    files: &[StateFile],
    stopped: bool,
    alive: impl Fn(u32) -> bool,
) -> Aggregate {
    aggregate_files_by(files, stopped, |f| alive(f.pid))
}

/// Parse `/proc/<pid>/stat` into `(state_char, start_time_ticks)` (fields 3 and 22).
/// Splits after the LAST `')'` so process names containing spaces or parentheses parse safely.
fn parse_proc_stat(stat: &str) -> Option<(char, u64)> {
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    // Field 3 was consumed above; fields 4..=21 are 18 tokens, so nth(18) is field 22 (starttime).
    let start_ticks = fields.nth(18)?.parse::<u64>().ok()?;
    Some((state, start_ticks))
}

fn read_proc_stat(pid: u32) -> Option<(char, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat(&stat)
}

/// Read `/proc/<pid>/stat` field 22 (`starttime` in clock ticks since boot).
pub fn process_start_time_ticks(pid: u32) -> Option<u64> {
    read_proc_stat(pid).map(|(_, ticks)| ticks)
}

/// Check whether `pid` is alive (excluding zombies `'Z'` and dead `'X'` processes).
pub fn pid_alive(pid: u32) -> bool {
    pid_alive_with_start(pid, 0)
}

/// Check whether `pid` is alive (not zombie `'Z'` or dead `'X'`) and, when `expected_start > 0`,
/// still has the same `/proc/<pid>/stat` field 22 start time (defeating PID reuse).
pub fn pid_alive_with_start(pid: u32, expected_start: u64) -> bool {
    let Some((state, start_ticks)) = read_proc_stat(pid) else {
        return false;
    };
    if state == 'Z' || state == 'X' {
        return false;
    }
    expected_start == 0 || start_ticks == expected_start
}

/// Real UID of the current process via `getuid(2)`.
pub fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

fn fallback_tmp_dir() -> PathBuf {
    PathBuf::from(format!("/tmp/linux-desktop-mcp-{}", current_uid()))
}

/// State directory: `$LINUX_DESKTOP_MCP_STATE_DIR` (override), else
/// `$XDG_RUNTIME_DIR/linux-desktop-mcp`, else the per-uid `/tmp` fallback used for the socket.
pub fn state_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("LINUX_DESKTOP_MCP_STATE_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => PathBuf::from(dir).join("linux-desktop-mcp"),
        None => fallback_tmp_dir(),
    }
}

/// Create `dir` with mode `0700` if missing, unconditionally refusing symlinks and non-directories.
/// When `strict_tmp` is true (used for the `/tmp` fallback), also enforces `uid == current_uid()`
/// and `mode & 0o777 == 0o700` to guard against `/tmp` squatting.
pub fn ensure_private_dir(dir: &Path, strict_tmp: bool) -> Result<()> {
    let verify = |meta: std::fs::Metadata| -> Result<()> {
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            bail!(
                "Refusing to use directory {}: path must be a real directory (not a symlink or file)",
                dir.display()
            );
        }
        if strict_tmp {
            let uid = current_uid();
            let mode = meta.permissions().mode() & 0o777;
            if meta.uid() != uid || mode != 0o700 {
                bail!(
                    "Refusing to use directory {}: must be owned by uid {uid} with mode 0700 (found uid {} mode {:04o})",
                    dir.display(),
                    meta.uid(),
                    mode
                );
            }
        }
        Ok(())
    };

    match std::fs::symlink_metadata(dir) {
        Ok(meta) => verify(meta),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Err(err) = std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                && err.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(err)
                    .with_context(|| format!("Failed to create directory {}", dir.display()));
            }
            let meta = std::fs::symlink_metadata(dir)
                .with_context(|| format!("Failed to stat directory {}", dir.display()))?;
            verify(meta)
        }
        Err(e) => Err(e).with_context(|| format!("Failed to stat directory {}", dir.display())),
    }
}

pub fn ensure_dir(dir: &Path) -> Result<()> {
    let fallback = fallback_tmp_dir();
    let strict_tmp = dir == fallback || dir.starts_with(&fallback);
    ensure_private_dir(dir, strict_tmp)
}

pub fn stop_path(dir: &Path) -> PathBuf {
    dir.join("STOP")
}

/// How long a daemon-issued picker offer remains valid after `open_picker` creates it.
pub const PICKER_OFFER_TTL_MS: u64 = 30_000;

/// Pending picker card offer issued by a daemon in memory and published in its `state-<pid>.json`
/// so the overlay displays the session picker card. Never trusted from disk by the daemon: the
/// daemon validates `offer_handover` solely against its own in-memory issued offer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickerOffer {
    pub token: String,
    pub created_ms: u64,
    #[serde(default)]
    pub candidates: Vec<HandoverCandidate>,
}

/// Generate a 128-bit random hex picker token (from `/dev/urandom`).
pub fn generate_picker_token() -> String {
    static FALLBACK_SEQ: AtomicU64 = AtomicU64::new(1);
    let mut bytes = [0u8; 16];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    if !ok {
        let hi = now_ms() ^ (u64::from(std::process::id()) << 32);
        let lo = FALLBACK_SEQ
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15);
        bytes[..8].copy_from_slice(&hi.to_le_bytes());
        bytes[8..].copy_from_slice(&lo.to_le_bytes());
    }
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// True when `offer` is within [`PICKER_OFFER_TTL_MS`] of `now` (and not bogusly far in the future).
pub fn is_picker_offer_fresh(offer: &PickerOffer, now: u64) -> bool {
    !offer.token.is_empty()
        && offer.created_ms <= now.saturating_add(5_000)
        && now.saturating_sub(offer.created_ms) <= PICKER_OFFER_TTL_MS
}

pub fn state_file_path(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("state-{pid}.json"))
}

/// Per-daemon Unix socket receiving Allow/Deny decisions from the overlay / notification handler.
pub fn approve_socket_path(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("approve-{pid}.sock"))
}

/// Single companion-canvas Unix socket (`0600`, `SO_PEERCRED`) served by `linux-desktop-mcp overlay`.
pub fn overlay_socket_path(dir: &Path) -> PathBuf {
    dir.join("overlay.sock")
}

pub fn stop_active(dir: &Path) -> bool {
    stop_path(dir).exists()
}

/// `Err` with the user-facing message if the panic stop is active.
pub fn check_stop(dir: &Path) -> Result<()> {
    if stop_active(dir) {
        bail!(STOP_MESSAGE);
    }
    Ok(())
}

/// Atomically create the STOP file (`O_CREAT | O_EXCL`). Returns `false` if it already existed.
pub fn engage_stop(dir: &Path) -> Result<bool> {
    ensure_dir(dir)?;
    let path = stop_path(dir);
    match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut f) => {
            writeln!(f, "{}", now_ms())
                .with_context(|| format!("Failed to write {}", path.display()))?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e).with_context(|| format!("Failed to create {}", path.display())),
    }
}

/// Remove the STOP file. Returns `false` if it did not exist.
pub fn release_stop(dir: &Path) -> Result<bool> {
    match std::fs::remove_file(stop_path(dir)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).context("Failed to remove STOP file"),
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn write_state_file_direct(dir: &Path, file: &StateFile) -> Result<()> {
    let final_path = state_file_path(dir, file.pid);
    let tmp = dir.join(format!(".state-{}.tmp", file.pid));
    let payload = serde_json::to_vec(file)?;
    match std::fs::write(&tmp, &payload) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ensure_dir(dir)?;
            std::fs::write(&tmp, &payload)
                .with_context(|| format!("Failed to write {}", tmp.display()))?;
        }
        Err(e) => return Err(e).with_context(|| format!("Failed to write {}", tmp.display())),
    }
    std::fs::rename(&tmp, &final_path)
        .with_context(|| format!("Failed to rename to {}", final_path.display()))
}

/// Atomically (temp file + rename) write `file` as `state-<pid>.json`.
pub fn write_state_file(dir: &Path, file: &StateFile) -> Result<()> {
    ensure_dir(dir)?;
    write_state_file_direct(dir, file)
}

fn parse_state_filename_pid(name: &str) -> Option<u32> {
    name.strip_prefix("state-")?
        .strip_suffix(".json")?
        .parse::<u32>()
        .ok()
}

fn parse_approve_socket_pid(name: &str) -> Option<u32> {
    name.strip_prefix("approve-")?
        .strip_suffix(".sock")?
        .parse::<u32>()
        .ok()
}

/// Parse every valid `state-<pid>.json` in `dir` whose filename PID matches its JSON PID.
pub fn read_state_files(dir: &Path) -> Vec<StateFile> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            let file_pid = parse_state_filename_pid(&name)?;
            let bytes = std::fs::read(e.path()).ok()?;
            let sf = serde_json::from_slice::<StateFile>(&bytes).ok()?;
            (sf.pid == file_pid).then_some(sf)
        })
        .collect()
}

/// Aggregate everything in `dir` using real `/proc` liveness (including zombie and PID-reuse checks).
pub fn aggregate(dir: &Path) -> Aggregate {
    aggregate_files_by(&read_state_files(dir), stop_active(dir), |f| {
        pid_alive_with_start(f.pid, f.start_time_ticks)
    })
}

/// Delete dead, zombie, PID-reused, mismatched-PID, or corrupt `state-*.json` files,
/// as well as stale `.state-*.tmp` files older than 30 seconds.
pub fn prune_dead(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let path = entry.path();

        if name.starts_with("state-") && name.ends_with(".json") {
            let Some(file_pid) = parse_state_filename_pid(&name) else {
                let _ = std::fs::remove_file(&path);
                continue;
            };
            let bytes = match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => continue,
            };
            let Ok(sf) = serde_json::from_slice::<StateFile>(&bytes) else {
                let _ = std::fs::remove_file(&path);
                continue;
            };
            if sf.pid != file_pid || !pid_alive_with_start(sf.pid, sf.start_time_ticks) {
                let _ = std::fs::remove_file(&path);
            }
        } else if name.starts_with(".state-") && name.ends_with(".tmp") {
            let is_stale = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > STALE_TMP_AGE);
            if is_stale {
                let _ = std::fs::remove_file(&path);
            }
        } else if let Some(pid) = parse_approve_socket_pid(&name)
            && !pid_alive(pid)
        {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// What a tool call does to the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    /// Reading or acting where the user is not (see [`State::Background`]).
    Background,
    Observing,
    Controlling,
}

/// Tools that change desktop state (and therefore are gated by read-only mode and STOP).
pub fn is_mutating_tool(name: &str) -> bool {
    matches!(
        name,
        "desktop_focus"
            | "desktop_window"
            | "desktop_press"
            | "desktop_double_click"
            | "desktop_long_press"
            | "desktop_drag"
            | "desktop_scroll"
            | "desktop_type"
            | "desktop_fill"
            | "desktop_hotkey"
            | "desktop_launch"
            | "desktop_tab"
    )
}

/// [`is_mutating_tool`] for one call: `desktop_tab` without an action only reads.
pub fn is_mutating_call(name: &str, args: &Value) -> bool {
    let reads = name == "desktop_tab"
        && ["text", "key", "press"]
            .iter()
            .all(|k| matches!(args.get(*k), None | Some(Value::Null | Value::Bool(false))));
    is_mutating_tool(name) && !reads
}

/// Classify a tool call. `desktop_wait` (and unknown tools) do not change state.
pub fn classify_tool(name: &str, args: &Value) -> Option<Activity> {
    match name {
        "desktop_snapshot"
        | "desktop_list_windows"
        | "desktop_get_text"
        | "desktop_wait_for"
        | "desktop_zoom"
        | "desktop_ocr"
        | "desktop_review"
        | "desktop_cursor" => Some(Activity::Observing),
        "desktop_tab" if !is_mutating_call(name, args) => Some(Activity::Observing),
        "desktop_request_screen" => Some(Activity::Background),
        // Companion canvas tools never send input or read the screen; they render their own
        // "agent"-tagged surfaces without flashing the screen border or background badge.
        "overlay_bubble" | "overlay_clear" | "overlay_text" | "overlay_image" | "overlay_draw" => {
            None
        }
        // Lanes are background only.
        "desktop_batch" if args.get("lanes").is_some_and(|v| !v.is_null()) => {
            Some(Activity::Background)
        }
        "desktop_batch" => {
            let mut result = None;
            for a in args
                .get("actions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let tool = a.get("tool").and_then(Value::as_str).unwrap_or("");
                match classify_tool(tool, a.get("args").unwrap_or(&Value::Null)) {
                    Some(Activity::Controlling) => return Some(Activity::Controlling),
                    Some(Activity::Observing) => result = Some(Activity::Observing),
                    Some(Activity::Background) | None => {}
                }
            }
            result
        }
        n if is_mutating_tool(n) => Some(Activity::Controlling),
        _ => None,
    }
}

/// Normalize a client name (from MCP `initialize` `clientInfo.name`) so status output stays
/// single-line and bounded.
pub fn sanitize_client_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    cleaned.trim().to_string()
}

struct Data {
    state: State,
    since_ms: u64,
    last_activity_ms: u64,
    last_activity: tokio::time::Instant,
    last_written: tokio::time::Instant,
    target: String,
    client: String,
    busy: u32,
    last_overlay_spawn: Option<tokio::time::Instant>,
    linger_task_started: bool,
    pending_prompt: Option<PendingPrompt>,
    active_lease: Option<ActiveLease>,
    handover_candidates: Vec<HandoverCandidate>,
    pending_picker: Option<PickerOffer>,
    status: Option<AgentStatus>,
    /// Session that owns `status` (cleared when it disconnects).
    status_session: u64,
    /// Last look at the screen that did not (yet) start a task.
    last_look: Option<(u64, tokio::time::Instant)>,
}

impl Data {
    fn effective_state(&self) -> State {
        if self.active_lease.is_some() {
            State::Lease
        } else if self.pending_prompt.is_some() {
            State::Asking
        } else {
            self.state
        }
    }
}

struct Inner {
    dir: PathBuf,
    pid: u32,
    start_time_ticks: u64,
    read_only: bool,
    publish: AtomicBool,
    spawn_overlay: AtomicBool,
    own_screen: AtomicBool,
    notify: Arc<Notify>,
    data: Mutex<Data>,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, Data> {
        self.data.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self, d: &Data) {
        if !self.publish.load(Ordering::Acquire) {
            return;
        }
        let target = if let Some(l) = &d.active_lease {
            l.window_label.clone()
        } else if let Some(p) = &d.pending_prompt {
            p.window_label.clone()
        } else {
            d.target.clone()
        };
        let file = StateFile {
            pid: self.pid,
            state: d.effective_state(),
            since_ms: d.since_ms,
            last_activity_ms: d.last_activity_ms,
            target,
            client: d.client.clone(),
            read_only: self.read_only,
            start_time_ticks: self.start_time_ticks,
            pending_prompt: d.pending_prompt.clone(),
            active_lease: d.active_lease.clone(),
            handover_candidates: d.handover_candidates.clone(),
            pending_picker: d.pending_picker.clone(),
            status: d.status.clone(),
            own_screen: self.own_screen.load(Ordering::Relaxed),
        };
        if let Err(err) = write_state_file_direct(&self.dir, &file) {
            eprintln!("linux-desktop-mcp: activity state write failed: {err:#}");
        }
    }

    fn maybe_mark_spawn_overlay(&self, d: &mut Data, now_inst: tokio::time::Instant) -> bool {
        if self.publish.load(Ordering::Acquire) && self.spawn_overlay.load(Ordering::Relaxed) {
            let due = d
                .last_overlay_spawn
                .is_none_or(|t| t.elapsed() >= MIN_OVERLAY_RESPAWN);
            if due {
                d.last_overlay_spawn = Some(now_inst);
                return true;
            }
        }
        false
    }

    fn remove_file_if_publishing(&self) {
        if self.publish.swap(false, Ordering::AcqRel) {
            let _ = std::fs::remove_file(state_file_path(&self.dir, self.pid));
        }
    }

    fn end_activity(&self) {
        let should_notify = {
            let mut d = self.lock();
            d.busy = d.busy.saturating_sub(1);
            d.last_activity = tokio::time::Instant::now();
            // A long call (a wait, a batch) ends well after it began: "thinking" starts now.
            d.last_activity_ms = now_ms();
            d.busy == 0 && d.state != State::Idle
        };
        if should_notify {
            self.notify.notify_one();
        }
    }

    fn ensure_linger_task(self: &Arc<Self>, d: &mut Data) {
        if d.linger_task_started {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        d.linger_task_started = true;
        let weak = Arc::downgrade(self);
        let notify = Arc::clone(&self.notify);
        handle.spawn(linger_loop(weak, notify));
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.remove_file_if_publishing();
        self.notify.notify_waiters();
    }
}

/// Event-driven linger loop: 0 Hz wakeups when idle or busy, exact `LINGER` deadline once idle.
async fn linger_loop(weak: Weak<Inner>, notify: Arc<Notify>) {
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let Some(inner) = weak.upgrade() else {
            break;
        };

        let deadline = {
            let mut d = inner.lock();
            if d.state != State::Idle && d.busy == 0 {
                let target = d.last_activity + LINGER;
                let now = tokio::time::Instant::now();
                if now >= target {
                    d.state = State::Idle;
                    d.since_ms = now_ms();
                    d.last_written = now;
                    d.target.clear();
                    d.client.clear();
                    inner.write(&d);
                    None
                } else {
                    Some(target)
                }
            } else {
                None
            }
        };

        // Drop the strong reference before awaiting so `ActivityTracker` drop can free `Inner`.
        drop(inner);

        match deadline {
            None => notified.await,
            Some(target) => {
                tokio::select! {
                    () = tokio::time::sleep_until(target) => {}
                    () = notified => {}
                }
            }
        }
    }
}

/// RAII guard returned by [`ActivityTracker::begin`]. Dropping it decrements the busy counter,
/// restarts the linger timer, and wakes the linger task — even on async cancellation or panic.
#[must_use = "dropping ActivityGuard immediately ends the tracked activity"]
pub struct ActivityGuard {
    inner: Arc<Inner>,
}

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        self.inner.end_activity();
    }
}

/// Per-process activity publisher. Cheap to clone-share; owned by `McpServer`.
pub struct ActivityTracker {
    inner: Arc<Inner>,
}

impl ActivityTracker {
    /// `publish = false` only evaluates the STOP file (used by tests and embedded servers).
    pub fn new(dir: PathBuf, read_only: bool, publish: bool, spawn_overlay: bool) -> Self {
        let now = tokio::time::Instant::now();
        let wall_now = now_ms();
        let pid = std::process::id();
        let start_time_ticks = process_start_time_ticks(pid).unwrap_or(0);
        if publish && let Err(err) = ensure_dir(&dir) {
            eprintln!("linux-desktop-mcp: activity state dir init failed: {err:#}");
        }
        let inner = Arc::new(Inner {
            dir,
            pid,
            start_time_ticks,
            read_only,
            publish: AtomicBool::new(publish),
            spawn_overlay: AtomicBool::new(spawn_overlay),
            own_screen: AtomicBool::new(false),
            notify: Arc::new(Notify::new()),
            data: Mutex::new(Data {
                state: State::Idle,
                since_ms: wall_now,
                last_activity_ms: wall_now,
                last_activity: now,
                last_written: now,
                target: String::new(),
                client: String::new(),
                busy: 0,
                last_overlay_spawn: None,
                linger_task_started: false,
                pending_prompt: None,
                active_lease: None,
                handover_candidates: Vec::new(),
                pending_picker: None,
                status: None,
                status_session: 0,
                last_look: None,
            }),
        });
        if publish {
            let mut d = inner.lock();
            inner.write(&d);
            inner.ensure_linger_task(&mut d);
        }
        Self { inner }
    }

    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    pub fn publishing(&self) -> bool {
        self.inner.publish.load(Ordering::Acquire)
    }

    /// Enable or disable state-file publishing in place (safe against Drop ordering races).
    pub fn set_publish(&self, publish: bool) {
        if publish {
            if let Err(err) = ensure_dir(&self.inner.dir) {
                eprintln!("linux-desktop-mcp: activity state dir init failed: {err:#}");
            }
            let mut d = self.inner.lock();
            let was = self.inner.publish.swap(true, Ordering::AcqRel);
            if !was {
                d.last_written = tokio::time::Instant::now();
                self.inner.write(&d);
            }
            self.inner.ensure_linger_task(&mut d);
        } else {
            self.inner.remove_file_if_publishing();
        }
    }

    /// Toggle whether `begin()` auto-spawns the border overlay when transitioning from idle.
    pub fn set_spawn_overlay(&self, spawn_overlay: bool) {
        self.inner
            .spawn_overlay
            .store(spawn_overlay, Ordering::Relaxed);
    }

    /// All work happens on a virtual screen: never a border or a handover offer on the user's.
    pub fn set_own_screen(&self) {
        self.inner.own_screen.store(true, Ordering::Relaxed);
    }

    fn own_screen(&self) -> bool {
        self.inner.own_screen.load(Ordering::Relaxed)
    }

    pub fn check_stop(&self) -> Result<()> {
        check_stop(&self.inner.dir)
    }

    /// A tool call starts. Raises the state (never lowers it), marks the tracker busy, and
    /// returns an [`ActivityGuard`] that automatically ends the activity on drop.
    pub fn begin(&self, activity: Activity, target: &str) -> ActivityGuard {
        self.begin_for(activity, target, "")
    }

    /// Like [`Self::begin`], attributing the activity to `client` (e.g. `saathi`, `claude-code`).
    pub fn begin_for(&self, activity: Activity, target: &str, client: &str) -> ActivityGuard {
        let inner = &self.inner;
        let client = sanitize_client_name(client);
        let (should_spawn_overlay, cancel_linger) = {
            let mut d = inner.lock();
            d.busy += 1;
            let want = match activity {
                _ if inner.own_screen.load(Ordering::Relaxed) => State::Background,
                Activity::Background => State::Background,
                Activity::Observing => State::Observing,
                Activity::Controlling => State::Controlling,
            };
            let was_idle = d.state == State::Idle;
            let new_state = d.state.max(want);
            let state_changed = new_state != d.state;
            // Never overwrite a Controlling target/client with a nested/lingering Observing one.
            let target_changed = !target.is_empty() && want >= d.state && d.target != target;
            let client_changed = !client.is_empty() && want >= d.state && d.client != client;
            let now_inst = tokio::time::Instant::now();
            let now = now_ms();
            let stale_write = d.last_written.elapsed() > PERSIST_REFRESH;
            d.last_activity = now_inst;
            d.last_activity_ms = now;
            if state_changed {
                d.state = new_state;
                d.since_ms = now;
            }
            if target_changed {
                d.target = target.to_string();
            }
            if client_changed {
                d.client = client;
            }
            if state_changed || target_changed || client_changed || stale_write {
                d.last_written = now_inst;
                inner.write(&d);
            }
            let spawn = if was_idle
                && inner.publish.load(Ordering::Acquire)
                && inner.spawn_overlay.load(Ordering::Relaxed)
            {
                let due = d
                    .last_overlay_spawn
                    .is_none_or(|t| t.elapsed() >= MIN_OVERLAY_RESPAWN);
                if due {
                    d.last_overlay_spawn = Some(now_inst);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            (spawn, d.busy == 1)
        };

        if cancel_linger {
            inner.notify.notify_one();
        }
        if should_spawn_overlay && !crate::overlay::overlay_running(&inner.dir) {
            spawn_overlay_detached(&inner.dir);
        }

        ActivityGuard {
            inner: Arc::clone(inner),
        }
    }

    /// Publish or clear a pending screen-request prompt in `state-<pid>.json`.
    pub fn set_pending_prompt(&self, prompt: Option<PendingPrompt>) {
        let should_spawn = {
            let mut d = self.inner.lock();
            if d.pending_prompt == prompt {
                return;
            }
            let now_inst = tokio::time::Instant::now();
            let now = now_ms();
            let spawn = prompt.is_some() && self.inner.maybe_mark_spawn_overlay(&mut d, now_inst);
            d.pending_prompt = prompt;
            d.last_activity = now_inst;
            d.last_activity_ms = now;
            d.last_written = now_inst;
            self.inner.write(&d);
            spawn
        };
        if should_spawn && !crate::overlay::overlay_running(&self.inner.dir) {
            spawn_overlay_detached(&self.inner.dir);
        }
    }

    /// Publish or clear an active screen lease or handover in `state-<pid>.json`.
    pub fn set_active_lease(&self, lease: Option<ActiveLease>) {
        let should_spawn = {
            let mut d = self.inner.lock();
            if d.active_lease == lease {
                return;
            }
            let now_inst = tokio::time::Instant::now();
            let now = now_ms();
            let spawn = lease.is_some() && self.inner.maybe_mark_spawn_overlay(&mut d, now_inst);
            d.active_lease = lease;
            d.last_activity = now_inst;
            d.last_activity_ms = now;
            d.last_written = now_inst;
            self.inner.write(&d);
            spawn
        };
        if should_spawn && !crate::overlay::overlay_running(&self.inner.dir) {
            spawn_overlay_detached(&self.inner.dir);
        }
    }

    /// Publish the current daemon's connected sessions with a window (for the `handover` picker).
    pub fn set_handover_candidates(&self, candidates: Vec<HandoverCandidate>) {
        if self.own_screen() {
            return;
        }
        let mut d = self.inner.lock();
        if d.handover_candidates == candidates {
            return;
        }
        d.handover_candidates = candidates;
        d.last_written = tokio::time::Instant::now();
        self.inner.write(&d);
    }

    /// Publish or clear this daemon's active session-picker offer in `state-<pid>.json` (spawns
    /// the overlay if not running so the picker card appears visibly on screen).
    pub fn set_pending_picker(&self, picker: Option<PickerOffer>) {
        let should_spawn = {
            let mut d = self.inner.lock();
            if d.pending_picker == picker {
                return;
            }
            let now_inst = tokio::time::Instant::now();
            let spawn = picker.is_some() && self.inner.maybe_mark_spawn_overlay(&mut d, now_inst);
            d.pending_picker = picker;
            d.last_written = now_inst;
            self.inner.write(&d);
            spawn
        };
        if should_spawn && !crate::overlay::overlay_running(&self.inner.dir) {
            spawn_overlay_detached(&self.inner.dir);
        }
    }

    /// Record what `session` is doing in plain words, for the on-screen status. An input action
    /// starts a task; a look at the screen only continues one, or starts it when repeated.
    pub fn track_action(&self, session: u64, words: &str, kind: Activity) {
        if !self.publishing() {
            return;
        }
        let mut d = self.inner.lock();
        let now = tokio::time::Instant::now();
        let running = d.status_session == session && d.status.as_ref().is_some_and(|s| !s.done);
        if !running && kind != Activity::Controlling {
            let again = d
                .last_look
                .is_some_and(|(s, t)| s == session && now.duration_since(t) < TASK_LOOK_WINDOW);
            d.last_look = Some((session, now));
            if !again {
                return;
            }
        }
        let mut next = if running {
            d.status.clone().unwrap_or_default()
        } else {
            AgentStatus {
                updated_ms: now_ms(),
                looked_only: true,
                ..AgentStatus::default()
            }
        };
        next.looked_only &= kind == Activity::Observing;
        next.action = sanitize_note(words);
        next.background = kind == Activity::Background || self.own_screen();
        d.status_session = session;
        if d.status.as_ref() != Some(&next) {
            d.status = Some(next);
            d.last_activity_ms = now_ms();
            d.last_written = now;
            self.inner.write(&d);
        }
    }

    /// Show the agent's own `note`, or (`done`) that its task is finished.
    pub fn set_status(&self, session: u64, note: &str, done: bool) {
        if !self.publishing() {
            return;
        }
        let should_spawn = {
            let mut d = self.inner.lock();
            let now_inst = tokio::time::Instant::now();
            let now = now_ms();
            let mut next = match &d.status {
                Some(s) if d.status_session == session && !s.done => s.clone(),
                _ => AgentStatus {
                    looked_only: true,
                    ..AgentStatus::default()
                },
            };
            next.note = sanitize_note(note);
            next.done = done;
            next.updated_ms = now;
            d.status_session = session;
            d.status = Some(next);
            d.last_look = None;
            if done && d.busy == 0 {
                // Say "finished" now, not after the last action's linger.
                d.state = State::Idle;
                d.target.clear();
                d.client.clear();
            }
            d.last_activity_ms = now;
            d.last_written = now_inst;
            self.inner.write(&d);
            self.inner.maybe_mark_spawn_overlay(&mut d, now_inst)
        };
        if should_spawn && !crate::overlay::overlay_running(&self.inner.dir) {
            spawn_overlay_detached(&self.inner.dir);
        }
    }

    /// `session` disconnected: its unfinished task goes with it. "Finished" stays until it expires,
    /// since one-shot clients disconnect right after saying so.
    pub fn clear_status(&self, session: u64) {
        let mut d = self.inner.lock();
        if d.status_session == session && d.status.take_if(|s| !s.done).is_some() {
            d.last_written = tokio::time::Instant::now();
            self.inner.write(&d);
        }
    }

    /// Remove this process's state file (clean shutdown).
    pub fn shutdown(&self) {
        self.inner.remove_file_if_publishing();
    }
}

/// Spawn `current_exe() overlay` detached (own process group, stdio null) using async
/// `tokio::process::Command` and reap asynchronously without leaking OS threads.
pub fn spawn_overlay_detached(dir: &Path) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let Ok(exe) = std::env::current_exe() else {
        eprintln!("linux-desktop-mcp: could not determine current executable for overlay");
        return;
    };
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("overlay")
        .env("LINUX_DESKTOP_MCP_STATE_DIR", dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(false)
        .process_group(0);
    match cmd.spawn() {
        Ok(mut child) => {
            handle.spawn(async move {
                let _ = child.wait().await;
            });
        }
        Err(err) => eprintln!("linux-desktop-mcp: could not start overlay: {err}"),
    }
}

/// Human status line.
pub fn status_line(agg: &Aggregate) -> String {
    if agg.stopped {
        return "STOPPED".to_string();
    }
    match agg.state {
        State::Idle => "idle".to_string(),
        s => {
            let head = if agg.client.is_empty() {
                s.as_str().to_string()
            } else {
                format!("{} {}", agg.client, s.as_str())
            };
            if agg.target.is_empty() {
                head
            } else {
                format!("{head} ({})", agg.target)
            }
        }
    }
}

/// One-line waybar custom-module JSON.
pub fn waybar_json(agg: &Aggregate) -> String {
    let (text, tooltip, class) = if agg.stopped {
        (
            "\u{1F6D1}",
            "Agent input STOPPED (run `linux-desktop-mcp resume`)".to_string(),
            "stopped",
        )
    } else {
        let actor = if agg.client.is_empty() {
            "Agent"
        } else {
            agg.client.as_str()
        };
        let with_target = |verb: &str| {
            if agg.target.is_empty() {
                format!("{actor} {verb}")
            } else {
                format!("{actor} {verb}: {}", agg.target)
            }
        };
        match agg.state {
            State::Idle => ("", "Agent idle".to_string(), "idle"),
            State::Background => (
                "\u{1F916}",
                with_target("working in the background"),
                "background",
            ),
            State::Observing => ("\u{1F916}", with_target("observing"), "observing"),
            State::Controlling => ("\u{1F916}", with_target("controlling"), "controlling"),
            State::Asking => ("\u{23F3}", with_target("asking for your screen"), "asking"),
            State::Lease => ("\u{1F916}", with_target("using your screen"), "lease"),
        }
    };
    serde_json::json!({ "text": text, "tooltip": tooltip, "class": class }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sf(pid: u32, state: State, last: u64, target: &str) -> StateFile {
        StateFile {
            pid,
            state,
            since_ms: 1,
            last_activity_ms: last,
            target: target.into(),
            client: String::new(),
            read_only: false,
            start_time_ticks: 0,
            pending_prompt: None,
            active_lease: None,
            handover_candidates: Vec::new(),
            pending_picker: None,
            status: None,
            own_screen: false,
        }
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ldm-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn work_on_a_virtual_screen_is_never_shown_as_use_of_the_users() {
        let dir = std::env::temp_dir().join(format!("ldm-own-screen-{}", std::process::id()));
        let t = ActivityTracker::new(dir.clone(), false, false, false);
        t.set_own_screen();
        t.set_publish(true);
        let _g = t.begin(Activity::Controlling, "gimp");
        t.track_action(1, "Clicking", Activity::Controlling);
        let agg = aggregate(&dir);
        assert_eq!(agg.state, State::Background);
        assert!(agg.own_screen);
        assert!(agg.status.unwrap().status.background);
        drop(_g);
        drop(t);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn aggregate_precedence() {
        let files = [
            sf(1, State::Observing, 10, "a"),
            sf(2, State::Controlling, 5, "kitty"),
            sf(3, State::Idle, 99, ""),
        ];
        let agg = aggregate_files(&files, false, |_| true);
        assert_eq!(agg.state, State::Controlling);
        assert_eq!(agg.target, "kitty");
        assert_eq!(agg.live, 3);
        assert!(!agg.stopped);

        let agg = aggregate_files(&files[..1], false, |_| true);
        assert_eq!(agg.state, State::Observing);
        let agg = aggregate_files(&files[2..], true, |_| true);
        assert_eq!(agg.state, State::Idle);
        assert!(agg.stopped);
        assert_eq!(aggregate_files(&[], false, |_| true), Aggregate::idle());
    }

    #[test]
    fn aggregate_ignores_dead_pids() {
        let files = [
            sf(1, State::Controlling, 5, "dead"),
            sf(2, State::Observing, 1, "alive"),
        ];
        let agg = aggregate_files(&files, false, |p| p == 2);
        assert_eq!(agg.state, State::Observing);
        assert_eq!(agg.target, "alive");
        assert_eq!(agg.live, 1);
        assert_eq!(aggregate_files(&files, false, |_| false).live, 0);
    }

    #[test]
    fn parse_proc_stat_handles_parens_and_spaces() {
        // Fields: 1(pid) 2(comm) 3(state) 4..=21 (18 fields) 22(starttime)
        let sample =
            "4242 (my (weird) proc) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 987654 99";
        assert_eq!(parse_proc_stat(sample), Some(('S', 987654)));

        let zombie = "4242 (zombie proc) Z 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 555 0";
        assert_eq!(parse_proc_stat(zombie), Some(('Z', 555)));
    }

    #[test]
    fn pid_alive_checks_self_and_start_time_reuse() {
        let me = std::process::id();
        let my_start = process_start_time_ticks(me).expect("self start ticks");
        assert!(my_start > 0);
        assert!(pid_alive(me));
        assert!(pid_alive_with_start(me, 0));
        assert!(pid_alive_with_start(me, my_start));
        // Wrong start time simulates PID reuse -> treated as dead.
        assert!(!pid_alive_with_start(me, my_start.wrapping_add(1)));
    }

    #[test]
    fn ensure_private_dir_refuses_symlinks_and_bad_mode() {
        let base = tmp_dir("private-dir");
        ensure_private_dir(&base, true).unwrap();

        // Symlink must be refused even when strict_tmp is false.
        let link = tmp_dir("private-dir-link");
        std::os::unix::fs::symlink(&base, &link).unwrap();
        assert!(ensure_private_dir(&link, false).is_err());
        assert!(ensure_private_dir(&link, true).is_err());
        std::fs::remove_file(&link).unwrap();

        // Mode 0755 must be refused when strict_tmp is true, allowed when false.
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ensure_private_dir(&base, true).is_err());
        assert!(ensure_private_dir(&base, false).is_ok());

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn prune_dead_removes_corrupt_mismatched_and_reused_files() {
        let dir = tmp_dir("prune");
        ensure_dir(&dir).unwrap();

        // 1. Corrupt JSON file
        let corrupt = dir.join("state-999999.json");
        std::fs::write(&corrupt, b"{not valid json").unwrap();

        // 2. Malformed filename
        let bad_name = dir.join("state-notapid.json");
        std::fs::write(&bad_name, b"{}").unwrap();

        // 3. Filename PID mismatches JSON PID
        let me = std::process::id();
        let my_start = process_start_time_ticks(me).unwrap();
        let mismatched_path = dir.join(format!("state-{}.json", me.saturating_add(1)));
        let mismatched = StateFile {
            pid: me,
            state: State::Observing,
            since_ms: 1,
            last_activity_ms: 1,
            target: "kitty".into(),
            client: String::new(),
            read_only: false,
            start_time_ticks: my_start,
            pending_prompt: None,
            active_lease: None,
            handover_candidates: Vec::new(),
            pending_picker: None,
            status: None,
            own_screen: false,
        };
        std::fs::write(&mismatched_path, serde_json::to_vec(&mismatched).unwrap()).unwrap();

        // 4. Valid current-process file should survive
        let valid = StateFile {
            pid: me,
            state: State::Controlling,
            since_ms: 1,
            last_activity_ms: 10,
            target: "kitty".into(),
            client: "saathi".into(),
            read_only: false,
            start_time_ticks: my_start,
            pending_prompt: None,
            active_lease: None,
            handover_candidates: Vec::new(),
            pending_picker: None,
            status: None,
            own_screen: false,
        };
        write_state_file(&dir, &valid).unwrap();

        // 5. Fresh temp file should survive
        let fresh_tmp = dir.join(".state-12345.tmp");
        std::fs::write(&fresh_tmp, b"partial").unwrap();

        prune_dead(&dir);

        assert!(!corrupt.exists());
        assert!(!bad_name.exists());
        assert!(!mismatched_path.exists());
        assert!(state_file_path(&dir, me).exists());
        assert!(fresh_tmp.exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn state_file_roundtrip_and_atomic_write() {
        let dir = tmp_dir("roundtrip");
        let f = sf(std::process::id(), State::Controlling, 42, "firefox");
        write_state_file(&dir, &f).unwrap();
        assert_eq!(read_state_files(&dir), vec![f.clone()]);
        // No temp file is left behind.
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![format!("state-{}.json", f.pid)]);
        let json: Value =
            serde_json::from_slice(&std::fs::read(state_file_path(&dir, f.pid)).unwrap()).unwrap();
        assert_eq!(json["state"], "controlling");
        assert_eq!(json["target"], "firefox");
        assert_eq!(json["read_only"], false);
        let agg = aggregate(&dir);
        assert_eq!(agg.state, State::Controlling);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn classifies_tools() {
        let none = json!({});
        for t in [
            "desktop_snapshot",
            "desktop_list_windows",
            "desktop_get_text",
        ] {
            assert_eq!(classify_tool(t, &none), Some(Activity::Observing), "{t}");
        }
        for t in [
            "desktop_press",
            "desktop_double_click",
            "desktop_long_press",
            "desktop_drag",
            "desktop_scroll",
            "desktop_type",
            "desktop_hotkey",
            "desktop_focus",
        ] {
            assert_eq!(classify_tool(t, &none), Some(Activity::Controlling), "{t}");
        }
        assert_eq!(classify_tool("desktop_wait", &none), None);
        let b = json!({"actions": [{"tool": "desktop_snapshot"}, {"tool": "desktop_wait"}]});
        assert_eq!(
            classify_tool("desktop_batch", &b),
            Some(Activity::Observing)
        );
        let b = json!({"actions": [{"tool": "desktop_snapshot"}, {"tool": "desktop_press"}]});
        assert_eq!(
            classify_tool("desktop_batch", &b),
            Some(Activity::Controlling)
        );
        let b = json!({"actions": [{"tool": "desktop_wait"}]});
        assert_eq!(classify_tool("desktop_batch", &b), None);
        assert_eq!(
            classify_tool("desktop_request_screen", &none),
            Some(Activity::Background)
        );
        assert_eq!(classify_tool("overlay_bubble", &none), None);
        assert_eq!(classify_tool("overlay_clear", &none), None);
        assert_eq!(classify_tool("overlay_text", &none), None);
        assert_eq!(classify_tool("overlay_image", &none), None);
        assert_eq!(classify_tool("overlay_draw", &none), None);
    }

    #[test]
    fn asking_and_lease_aggregate_above_controlling() {
        let dir = tmp_dir("asking-lease");
        let t = ActivityTracker::new(dir.clone(), false, true, false);
        let _bg = t.begin(Activity::Background, "gtk4_app");
        assert_eq!(aggregate(&dir).state, State::Background);

        let prompt = PendingPrompt {
            request_id: "r1".into(),
            reason: "tick I agree".into(),
            window_label: "gtk4_app".into(),
            steps: vec!["click chk \"I agree\"".into()],
            created_ms: 1000,
            deadline_ms: Some(6000),
            daemon_pid: std::process::id(),
            kind: PromptKind::Steps,
            estimate_s: None,
            offer_handover: false,
        };
        t.set_pending_prompt(Some(prompt.clone()));
        let agg = aggregate(&dir);
        assert_eq!(agg.state, State::Asking);
        assert_eq!(agg.pending_prompt, Some(prompt));
        assert_eq!(status_line(&agg), "asking (gtk4_app)");
        let wb: Value = serde_json::from_str(&waybar_json(&agg)).unwrap();
        assert_eq!(wb["class"], "asking");

        let lease = ActiveLease {
            request_id: "r1".into(),
            window_label: "gtk4_app".into(),
            ends_at_ms: 12_000,
            handover: false,
            daemon_pid: std::process::id(),
            estimate_updated_ms: None,
            hard_ends_at_ms: None,
            awaiting_estimate: false,
        };
        t.set_active_lease(Some(lease.clone()));
        let agg = aggregate(&dir);
        assert_eq!(agg.state, State::Lease);
        assert_eq!(agg.active_lease, Some(lease));
        assert_eq!(status_line(&agg), "lease (gtk4_app)");
        let wb: Value = serde_json::from_str(&waybar_json(&agg)).unwrap();
        assert_eq!(wb["class"], "lease");

        // Clearing lease and prompt returns immediately to Background (no linger).
        t.set_active_lease(None);
        t.set_pending_prompt(None);
        assert_eq!(aggregate(&dir).state, State::Background);

        t.shutdown();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stop_file_roundtrip() {
        let dir = tmp_dir("stop");
        assert!(check_stop(&dir).is_ok());
        assert!(engage_stop(&dir).unwrap());
        assert!(!engage_stop(&dir).unwrap());
        assert!(stop_active(&dir));
        assert!(
            check_stop(&dir)
                .unwrap_err()
                .to_string()
                .contains("panic stop is active")
        );
        assert!(release_stop(&dir).unwrap());
        assert!(!release_stop(&dir).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn waybar_and_status_formats() {
        let mut agg = Aggregate::idle();
        let v: Value = serde_json::from_str(&waybar_json(&agg)).unwrap();
        assert_eq!(v["text"], "");
        assert_eq!(v["class"], "idle");
        assert_eq!(status_line(&agg), "idle");

        agg.state = State::Controlling;
        agg.target = "kitty".into();
        let v: Value = serde_json::from_str(&waybar_json(&agg)).unwrap();
        assert_eq!(v["text"], "\u{1F916}");
        assert_eq!(v["tooltip"], "Agent controlling: kitty");
        assert_eq!(v["class"], "controlling");
        assert_eq!(status_line(&agg), "controlling (kitty)");

        agg.client = "saathi".into();
        agg.state = State::Controlling;
        agg.target = "thunar".into();
        assert_eq!(status_line(&agg), "saathi controlling (thunar)");
        let v: Value = serde_json::from_str(&waybar_json(&agg)).unwrap();
        assert_eq!(v["tooltip"], "saathi controlling: thunar");

        agg.state = State::Observing;
        agg.target.clear();
        assert_eq!(status_line(&agg), "saathi observing");
        agg.client.clear();
        assert_eq!(status_line(&agg), "observing");

        agg.stopped = true;
        assert_eq!(status_line(&agg), "STOPPED");
        let v: Value = serde_json::from_str(&waybar_json(&agg)).unwrap();
        assert_eq!(v["class"], "stopped");
    }

    #[test]
    fn notes_are_one_short_plain_line() {
        assert_eq!(sanitize_note("  a\n\tb\u{202E}c  "), "a bc");
        let long = sanitize_note(&"word ".repeat(60));
        assert!(long.chars().count() <= MAX_NOTE_CHARS && long.ends_with('…'));
    }

    #[tokio::test(start_paused = true)]
    async fn status_starts_with_input_or_repeated_looks_and_ends_with_done_or_disconnect() {
        let dir = tmp_dir("status");
        let t = ActivityTracker::new(dir.clone(), false, true, false);
        let status = || aggregate(&dir).status.map(|s| s.status);
        // One stray look is not a task; a second one soon after is.
        t.track_action(7, "Looking at the screen", Activity::Observing);
        assert!(status().is_none());
        t.track_action(7, "Looking at the screen", Activity::Observing);
        assert_eq!(status().unwrap().action, "Looking at the screen");
        assert!(status().unwrap().looked_only);
        // Notes survive the next actions.
        t.set_status(7, "Cropping the photo", false);
        t.track_action(7, "Clicking", Activity::Controlling);
        let s = status().unwrap();
        assert_eq!(
            (s.note.as_str(), s.action.as_str()),
            ("Cropping the photo", "Clicking")
        );
        // Once it has acted, looking again does not make it an onlooker.
        assert!(!s.looked_only);
        t.track_action(7, "Looking at the screen", Activity::Observing);
        assert!(!status().unwrap().looked_only);
        t.track_action(7, "Clicking", Activity::Controlling);
        // Another session leaving does not clear it; finishing shows at once, without linger.
        t.clear_status(8);
        assert!(status().is_some());
        drop(t.begin(Activity::Controlling, "gimp"));
        t.set_status(7, "Saved", true);
        let agg = aggregate(&dir);
        assert_eq!(agg.state, State::Idle);
        assert!(agg.status.unwrap().status.done);
        // The next input starts a new task without the old note.
        t.track_action(7, "Typing", Activity::Controlling);
        let s = status().unwrap();
        assert!(!s.done && s.note.is_empty());
        t.clear_status(7);
        assert!(status().is_none());
        // A one-shot client disconnects right after finishing: the user still sees it.
        t.set_status(9, "Saved", true);
        t.clear_status(9);
        assert!(status().unwrap().done);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn tracker_lingers_then_idles_and_cleans_up() {
        let dir = tmp_dir("tracker");
        let t = ActivityTracker::new(dir.clone(), false, true, false);
        assert_eq!(aggregate(&dir).state, State::Idle);
        {
            let _g = t.begin(Activity::Controlling, "kitty");
            assert_eq!(aggregate(&dir).state, State::Controlling);
            assert_eq!(aggregate(&dir).target, "kitty");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(aggregate(&dir).state, State::Controlling);
        // Observing does not lower an elevated state OR overwrite the Controlling target.
        {
            let _g = t.begin(Activity::Observing, "firefox");
            assert_eq!(aggregate(&dir).state, State::Controlling);
            assert_eq!(aggregate(&dir).target, "kitty");
        }
        // Still lingering just before the exact 2.0 s deadline.
        tokio::time::sleep(LINGER - Duration::from_millis(50)).await;
        assert_eq!(aggregate(&dir).state, State::Controlling);
        // Drops to Idle right at LINGER.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(aggregate(&dir).state, State::Idle);
        t.shutdown();
        assert!(read_state_files(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn tracker_set_publish_in_place_and_refresh_persist() {
        let dir = tmp_dir("tracker-publish");
        let t = ActivityTracker::new(dir.clone(), false, false, false);
        assert!(!t.publishing());
        assert!(read_state_files(&dir).is_empty());

        t.set_publish(true);
        assert!(t.publishing());
        assert_eq!(read_state_files(&dir).len(), 1);
        assert!(read_state_files(&dir)[0].start_time_ticks > 0);

        // Repeated calls while active persist last_activity_ms after > 500 ms.
        let _g1 = t.begin(Activity::Controlling, "kitty");
        tokio::time::advance(Duration::from_millis(600)).await;
        {
            let _g2 = t.begin(Activity::Controlling, "kitty");
        }
        drop(_g1);
        tokio::time::sleep(LINGER + Duration::from_millis(50)).await;
        assert_eq!(aggregate(&dir).state, State::Idle);

        t.set_publish(false);
        assert!(!t.publishing());
        assert!(read_state_files(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
