//! Cross-process "agent activity" state: which server processes are observing or
//! controlling the screen, plus the panic-stop (`STOP`) file.
//!
//! Every server process owns `state-<pid>.json` in the state directory. Readers (the
//! border overlay, `status`, `doctor`) aggregate all live files. A `STOP` file in the same
//! directory blocks every mutating tool in every process.

use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How long the state stays elevated after the last activity before dropping to idle.
pub const LINGER: Duration = Duration::from_secs(2);
const TICK: Duration = Duration::from_millis(200);
const MIN_OVERLAY_RESPAWN: Duration = Duration::from_secs(10);

pub const STOP_MESSAGE: &str =
    "Input blocked: panic stop is active (run `linux-desktop-mcp resume`)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Idle,
    Observing,
    Controlling,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Observing => "observing",
            State::Controlling => "controlling",
        }
    }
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
    pub read_only: bool,
}

/// Combined view over all live server processes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Aggregate {
    pub state: State,
    pub target: String,
    pub stopped: bool,
    /// Number of live server processes that have a state file.
    pub live: usize,
}

impl Aggregate {
    pub fn idle() -> Self {
        Self {
            state: State::Idle,
            target: String::new(),
            stopped: false,
            live: 0,
        }
    }
}

/// Pure aggregation: controlling beats observing beats idle; among processes in the winning
/// state the most recently active one supplies the target. Dead processes are ignored.
pub fn aggregate_files(
    files: &[StateFile],
    stopped: bool,
    alive: impl Fn(u32) -> bool,
) -> Aggregate {
    let mut agg = Aggregate {
        stopped,
        ..Aggregate::idle()
    };
    let mut best: Option<&StateFile> = None;
    for f in files.iter().filter(|f| alive(f.pid)) {
        agg.live += 1;
        let better = match best {
            None => true,
            Some(b) => (f.state, f.last_activity_ms) > (b.state, b.last_activity_ms),
        };
        if better {
            best = Some(f);
        }
    }
    if let Some(b) = best {
        agg.state = b.state;
        if b.state != State::Idle {
            agg.target = b.target.clone();
        }
    }
    agg
}

pub fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn current_uid() -> u32 {
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(u32::MAX)
}

/// State directory: `$LINUX_DESKTOP_MCP_STATE_DIR` (override), else
/// `$XDG_RUNTIME_DIR/linux-desktop-mcp`, else the per-uid `/tmp` fallback used for the socket.
pub fn state_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("LINUX_DESKTOP_MCP_STATE_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => PathBuf::from(dir).join("linux-desktop-mcp"),
        None => PathBuf::from(format!("/tmp/linux-desktop-mcp-{}", current_uid())),
    }
}

pub fn ensure_dir(dir: &Path) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("Failed to create state directory {}", dir.display()))
}

pub fn stop_path(dir: &Path) -> PathBuf {
    dir.join("STOP")
}

pub fn state_file_path(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("state-{pid}.json"))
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

/// Create the STOP file. Returns `false` if it already existed.
pub fn engage_stop(dir: &Path) -> Result<bool> {
    ensure_dir(dir)?;
    let path = stop_path(dir);
    let existed = path.exists();
    std::fs::write(&path, format!("{}\n", now_ms()))
        .with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(!existed)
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

/// Atomically (temp file + rename) write `file` as `state-<pid>.json`.
pub fn write_state_file(dir: &Path, file: &StateFile) -> Result<()> {
    ensure_dir(dir)?;
    let final_path = state_file_path(dir, file.pid);
    let tmp = dir.join(format!(".state-{}.tmp", file.pid));
    std::fs::write(&tmp, serde_json::to_vec(file)?)
        .with_context(|| format!("Failed to write {}", tmp.display()))?;
    std::fs::rename(&tmp, &final_path)
        .with_context(|| format!("Failed to rename to {}", final_path.display()))
}

/// Parse every `state-*.json` in `dir` (unparseable files are skipped).
pub fn read_state_files(dir: &Path) -> Vec<StateFile> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.flatten()
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with("state-") && n.ends_with(".json")
        })
        .filter_map(|e| std::fs::read(e.path()).ok())
        .filter_map(|b| serde_json::from_slice::<StateFile>(&b).ok())
        .collect()
}

/// Aggregate everything in `dir` using real `/proc` liveness.
pub fn aggregate(dir: &Path) -> Aggregate {
    aggregate_files(&read_state_files(dir), stop_active(dir), pid_alive)
}

/// Delete state files whose process is gone.
pub fn prune_dead(dir: &Path) {
    for f in read_state_files(dir) {
        if !pid_alive(f.pid) {
            let _ = std::fs::remove_file(state_file_path(dir, f.pid));
        }
    }
}

/// What a tool call does to the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Observing,
    Controlling,
}

/// Tools that change desktop state (and therefore are gated by read-only mode and STOP).
pub fn is_mutating_tool(name: &str) -> bool {
    matches!(
        name,
        "desktop_focus"
            | "desktop_press"
            | "desktop_double_click"
            | "desktop_long_press"
            | "desktop_drag"
            | "desktop_scroll"
            | "desktop_type"
            | "desktop_hotkey"
    )
}

/// Classify a tool call. `desktop_wait` (and unknown tools) do not change state.
pub fn classify_tool(name: &str, args: &Value) -> Option<Activity> {
    match name {
        "desktop_snapshot" | "desktop_list_windows" | "desktop_get_text" => {
            Some(Activity::Observing)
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
                match classify_tool(tool, &Value::Null) {
                    Some(Activity::Controlling) => return Some(Activity::Controlling),
                    Some(Activity::Observing) => result = Some(Activity::Observing),
                    None => {}
                }
            }
            result
        }
        n if is_mutating_tool(n) => Some(Activity::Controlling),
        _ => None,
    }
}

struct Data {
    state: State,
    since_ms: u64,
    last_activity_ms: u64,
    last_activity: tokio::time::Instant,
    target: String,
    busy: u32,
    last_overlay_spawn: Option<tokio::time::Instant>,
}

struct Inner {
    dir: PathBuf,
    pid: u32,
    read_only: bool,
    publish: bool,
    spawn_overlay: bool,
    data: Mutex<Data>,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, Data> {
        self.data.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self, d: &Data) {
        if !self.publish {
            return;
        }
        let file = StateFile {
            pid: self.pid,
            state: d.state,
            since_ms: d.since_ms,
            last_activity_ms: d.last_activity_ms,
            target: d.target.clone(),
            read_only: self.read_only,
        };
        if let Err(err) = write_state_file(&self.dir, &file) {
            eprintln!("linux-desktop-mcp: activity state write failed: {err:#}");
        }
    }

    fn remove(&self) {
        if self.publish {
            let _ = std::fs::remove_file(state_file_path(&self.dir, self.pid));
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.remove();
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
        let inner = Arc::new(Inner {
            dir,
            pid: std::process::id(),
            read_only,
            publish,
            spawn_overlay,
            data: Mutex::new(Data {
                state: State::Idle,
                since_ms: now_ms(),
                last_activity_ms: now_ms(),
                last_activity: now,
                target: String::new(),
                busy: 0,
                last_overlay_spawn: None,
            }),
        });
        if publish {
            inner.write(&inner.lock());
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let weak = Arc::downgrade(&inner);
                handle.spawn(async move {
                    loop {
                        tokio::time::sleep(TICK).await;
                        let Some(inner) = weak.upgrade() else { break };
                        let mut d = inner.lock();
                        if d.state != State::Idle
                            && d.busy == 0
                            && d.last_activity.elapsed() >= LINGER
                        {
                            d.state = State::Idle;
                            d.since_ms = now_ms();
                            d.target.clear();
                            inner.write(&d);
                        }
                    }
                });
            }
        }
        Self { inner }
    }

    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    pub fn publishing(&self) -> bool {
        self.inner.publish
    }

    pub fn check_stop(&self) -> Result<()> {
        check_stop(&self.inner.dir)
    }

    /// A tool call starts. Raises the state (never lowers it) and marks the tracker busy.
    pub fn begin(&self, activity: Activity, target: &str) {
        let inner = &self.inner;
        let mut d = inner.lock();
        d.busy += 1;
        let want = match activity {
            Activity::Observing => State::Observing,
            Activity::Controlling => State::Controlling,
        };
        let was_idle = d.state == State::Idle;
        let new_state = d.state.max(want);
        let changed = new_state != d.state || (!target.is_empty() && d.target != target);
        let now = now_ms();
        d.last_activity = tokio::time::Instant::now();
        d.last_activity_ms = now;
        if new_state != d.state {
            d.state = new_state;
            d.since_ms = now;
        }
        if !target.is_empty() {
            d.target = target.to_string();
        }
        if changed {
            inner.write(&d);
        }
        if was_idle && inner.publish && inner.spawn_overlay {
            let due = d
                .last_overlay_spawn
                .is_none_or(|t| t.elapsed() >= MIN_OVERLAY_RESPAWN);
            if due {
                d.last_overlay_spawn = Some(tokio::time::Instant::now());
                spawn_overlay_detached();
            }
        }
    }

    /// A tool call finished; the linger timer restarts now.
    pub fn end(&self) {
        let mut d = self.inner.lock();
        d.busy = d.busy.saturating_sub(1);
        d.last_activity = tokio::time::Instant::now();
    }

    /// Remove this process's state file (clean shutdown).
    pub fn shutdown(&self) {
        self.inner.remove();
    }
}

/// Spawn `current_exe() overlay` detached (own process group, stdio null). Failures are logged
/// to stderr only; the overlay's `flock` makes repeated spawns harmless.
pub fn spawn_overlay_detached() {
    use std::os::unix::process::CommandExt;
    let result = std::env::current_exe().and_then(|exe| {
        Command::new(exe)
            .arg("overlay")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
    });
    match result {
        Ok(mut child) => {
            // Reap quickly-exiting children (lock already held) without blocking the server.
            std::thread::spawn(move || {
                let _ = child.wait();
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
        s if agg.target.is_empty() => s.as_str().to_string(),
        s => format!("{} ({})", s.as_str(), agg.target),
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
        let with_target = |verb: &str| {
            if agg.target.is_empty() {
                format!("Agent {verb}")
            } else {
                format!("Agent {verb}: {}", agg.target)
            }
        };
        match agg.state {
            State::Idle => ("", "Agent idle".to_string(), "idle"),
            State::Observing => ("\u{1F916}", with_target("observing"), "observing"),
            State::Controlling => ("\u{1F916}", with_target("controlling"), "controlling"),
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
            read_only: false,
        }
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ldm-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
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

        agg.state = State::Observing;
        agg.target.clear();
        assert_eq!(status_line(&agg), "observing");

        agg.stopped = true;
        assert_eq!(status_line(&agg), "STOPPED");
        let v: Value = serde_json::from_str(&waybar_json(&agg)).unwrap();
        assert_eq!(v["class"], "stopped");
    }

    #[tokio::test(start_paused = true)]
    async fn tracker_lingers_then_idles_and_cleans_up() {
        let dir = tmp_dir("tracker");
        let t = ActivityTracker::new(dir.clone(), false, true, false);
        assert_eq!(aggregate(&dir).state, State::Idle);
        t.begin(Activity::Controlling, "kitty");
        assert_eq!(aggregate(&dir).state, State::Controlling);
        assert_eq!(aggregate(&dir).target, "kitty");
        t.end();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(aggregate(&dir).state, State::Controlling);
        // Observing does not lower an elevated state.
        t.begin(Activity::Observing, "");
        t.end();
        assert_eq!(aggregate(&dir).state, State::Controlling);
        tokio::time::sleep(LINGER + TICK * 3).await;
        assert_eq!(aggregate(&dir).state, State::Idle);
        t.shutdown();
        assert!(read_state_files(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
